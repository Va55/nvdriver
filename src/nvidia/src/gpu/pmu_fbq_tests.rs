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
    /// When set, the next injected reply uses this sequence instead of the
    /// last posted command's (a late reply for a cancelled request).
    reply_sequence: Option<u8>,
    /// Unread elements an injected reply leaves behind it in the message
    /// queue (zeroed, so unit 0).
    trailing: u32,
    /// Fails the copy of a reply out of its command element.
    fail_reply_copy: bool,
    /// With `fail_reply_copy`, also fails every queue-head read after it.
    fail_head_after_copy: bool,
    /// Fails `LPQ_HEAD` reads after a successful command-element reply copy.
    fail_head_after_successful_copy: bool,
    reply_copy_failed: bool,
    reply_copy_succeeded: bool,
    /// Byte written to `REQUEST_OFFSET + 4` by `interrupt_pass` (default `0`).
    reply_byte4: u8,
    /// Optional GV100 fan session binding (`Some((expected_transport, id))`; `None` ptr matches any).
    fan_binding: Option<(
        Option<*const Transport>,
        crate::gpu::fan_cooler::PmuFanIdentity,
    )>,
    /// Optional error returned by `init_done`.
    fail_init_done: Option<NvStatus>,
    /// `(unit, func, byte16)` captured on each published `LPQ_HEAD` store.
    published_lpq: Vec<(u8, u8, u8)>,
    /// Optional inspection of an LPQ element before a reply can overwrite it.
    inspect_lpq_post: Option<fn(&[u8])>,
    /// One-shot `(register, result)` overrides consumed in order on matching `read32` calls.
    read_overrides: std::collections::VecDeque<(u32, Result<u32, NvStatus>)>,
    /// One-shot failure of the next `MSGQ_TAIL` store; no store is issued.
    fail_tail_write: bool,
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
            reply_sequence: None,
            trailing: 0,
            fail_reply_copy: false,
            fail_head_after_copy: false,
            fail_head_after_successful_copy: false,
            reply_copy_failed: false,
            reply_copy_succeeded: false,
            reply_byte4: 0,
            fan_binding: None,
            fail_init_done: None,
            published_lpq: Vec::new(),
            inspect_lpq_post: None,
            read_overrides: std::collections::VecDeque::new(),
            fail_tail_write: false,
        }
    }

    fn element(&self, index: u32) -> &[u8] {
        let start = (LPQ_OFFSET + index * COMMAND_ELEMENT) as usize;
        &self.surface[start..start + COMMAND_ELEMENT as usize]
    }
}

pub(in crate::gpu) fn init_message(
    fields: &BTreeMap<String, u32>,
) -> [u8; MESSAGE_ELEMENT as usize] {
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

/// Build a 64-byte MSGQ element with arbitrary size, declared length,
/// classification bytes, sequence, flags, message number and checksum error.
#[allow(clippy::too_many_arguments)]
pub(in crate::gpu) fn message_element(
    unit: u8,
    size: u8,
    length: u16,
    b5: u8,
    b6: u8,
    sequence: u8,
    flags: u8,
    number: u16,
    bad: u16,
) -> [u8; MESSAGE_ELEMENT as usize] {
    let mut message = [0u8; MESSAGE_ELEMENT as usize];
    message[0] = unit;
    message[1] = size;
    message[3] = sequence;
    message[5] = b5;
    message[6] = b6;
    message[0xa..0xc].copy_from_slice(&length.to_le_bytes());
    message[0xc..0xe].copy_from_slice(&number.to_le_bytes());
    message[0x14] = sequence;
    message[0x15] = flags;
    let covered = ((usize::from(length) + 7) & !3).min(message.len());
    let total = message[..covered]
        .as_chunks::<2>()
        .0
        .iter()
        .fold(0u16, |sum, word| {
            sum.wrapping_add(u16::from_le_bytes(*word))
        });
    message[0xe..0x10].copy_from_slice(&bad.wrapping_sub(total).to_le_bytes());
    message
}

/// The reply element the oracle harness writes (its `fbq_message`).
fn reply_message(sequence: u8, reply: Reply) -> [u8; MESSAGE_ELEMENT as usize] {
    let (_, _, number, flags, _, bad, class) = reply;
    message_element(0x0f, 0x18, 0x14, 0x0f, class, sequence, flags, number, bad)
}

impl Io for Model {
    type Timeout = ();

    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if offset == LPQ_HEAD
            && ((self.fail_head_after_copy && self.reply_copy_failed)
                || (self.fail_head_after_successful_copy && self.reply_copy_succeeded))
        {
            return Err(NvStatus(0x999));
        }
        if self
            .read_overrides
            .front()
            .is_some_and(|&(reg, _)| reg == offset)
        {
            let (_, result) = self.read_overrides.pop_front().unwrap();
            if let Ok(value) = result {
                self.trace.push(format!("r:{offset:x}:{value:x}"));
            }
            return result;
        }
        let value = *self
            .registers
            .get(&offset)
            .unwrap_or_else(|| panic!("unexpected read {offset:#x}"));
        self.trace.push(format!("r:{offset:x}:{value:x}"));
        Ok(value)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        if offset == LPQ_HEAD {
            let elem = self.element(value.wrapping_add(ELEMENTS - 1) % ELEMENTS);
            if let Some(inspect) = self.inspect_lpq_post {
                inspect(elem);
            }
            self.published_lpq
                .push((elem[0x15], elem[0x16], elem[0x24]));
        }
        if offset == MSGQ_TAIL && core::mem::take(&mut self.fail_tail_write) {
            return Err(NvStatus(0x999));
        }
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
        if offset < MSGQ_OFFSET {
            if self.fail_reply_copy {
                self.reply_copy_failed = true;
                return Err(NvStatus(0x40));
            }
            self.reply_copy_succeeded = true;
        }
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
        let index = (self.registers[&LPQ_HEAD] + ELEMENTS - 1) % ELEMENTS;
        let start = (LPQ_OFFSET + index * COMMAND_ELEMENT) as usize;
        let sequence = self
            .reply_sequence
            .take()
            .unwrap_or(self.surface[start + 0xb]);
        self.surface[start + 0x18] = self.reply_byte4;
        self.surface[start + 0x19] = reply.4;
        self.surface[start + 0x24] = 0x77;
        let message = (MSGQ_OFFSET + reply.1 * MESSAGE_ELEMENT) as usize;
        self.surface[message..message + MESSAGE_ELEMENT as usize]
            .copy_from_slice(&reply_message(sequence, reply));
        self.registers
            .insert(MSGQ_HEAD, (reply.1 + 1 + self.trailing) % ELEMENTS);
        Ok(true)
    }

    fn init_done(&mut self) -> Result<(), NvStatus> {
        if let Some(err) = self.fail_init_done {
            return Err(err);
        }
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
        slot: Slot {
            queue: Queue::Low,
            index: 0,
            heap_offset: 0x100,
        },
        sequence: 5,
        bytes: 0x18,
        done: false,
        settled: false,
        reply_copy: ReplyCopy::None,
        fixed_surface: None,
        live_voltage_set: false,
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
    assert!(matches!(
        transport.pending,
        Some(Pending {
            done: true,
            reply_copy: ReplyCopy::None,
            ..
        })
    ));
}

/// Fails the interrupt query of the wait.
struct Broken(Model);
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
        self.0.bus_flush()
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
fn a_failed_wait_leaves_no_pending_request() {
    let (model, mut transport) = ready();
    let mut broken = Broken(model);
    let mut request = bootstrap_request(FALCON_FECS, true);
    assert_eq!(
        transport.execute(&mut broken, &mut request),
        Err(NvStatus(0x999))
    );
    assert_eq!(transport.pending, None);
    assert!(transport.last_execute_published());

    // A subsequent pre-publication failure on the same Transport must reset the flag.
    let mut short = [0u8; 8];
    assert_eq!(
        transport.execute(&mut broken, &mut short),
        Err(NvStatus::INVALID_ARGUMENT)
    );
    assert!(!transport.last_execute_published());
}

/// Fails one step of the post before any queue-head store occurs: the
/// queue-head read, the command element copy, the bus flush or the doorbell
/// write (matching `Io::write32`'s pre-store error contract).
struct FailDoorbell {
    inner: Model,
    fail_head_read: bool,
    fail_head_write: bool,
    fail_surface_write: bool,
    fail_bus_flush: bool,
}
impl Io for FailDoorbell {
    type Timeout = ();
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if self.fail_head_read && offset == Queue::Low.head() {
            return Err(NvStatus(0x40));
        }
        self.inner.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        if self.fail_head_write && offset == Queue::Low.head() {
            return Err(NvStatus(0x40));
        }
        self.inner.write32(offset, value)
    }
    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        self.inner.surface_read(offset, out)
    }
    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        if self.fail_surface_write {
            return Err(NvStatus(0x40));
        }
        self.inner.surface_write(offset, bytes)
    }
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        if self.fail_bus_flush {
            return Err(NvStatus(0x40));
        }
        self.inner.bus_flush()
    }
    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        self.inner.timeout_start()
    }
    fn timeout_check(&mut self, timeout: &mut (), line: u32) -> Result<NvStatus, NvStatus> {
        self.inner.timeout_check(timeout, line)
    }
    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        self.inner.interrupt_pass()
    }
    fn init_done(&mut self) -> Result<(), NvStatus> {
        self.inner.init_done()
    }
    fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus> {
        self.inner.gpu_section(begin)
    }
    fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus> {
        self.inner.falcon_lookup(falcon)
    }
}

fn fail_doorbell(inner: Model) -> FailDoorbell {
    FailDoorbell {
        inner,
        fail_head_read: false,
        fail_head_write: true,
        fail_surface_write: false,
        fail_bus_flush: false,
    }
}

#[test]
fn last_execute_published_distinguishes_pre_and_post_doorbell_failures() {
    let (model, mut transport) = ready();
    let mut pre = FailDoorbell {
        inner: model,
        fail_head_read: true,
        fail_head_write: false,
        fail_surface_write: false,
        fail_bus_flush: false,
    };
    let mut request = bootstrap_request(FALCON_FECS, true);
    assert_eq!(
        transport.execute(&mut pre, &mut request),
        Err(NvStatus(0x40))
    );
    assert!(!transport.last_execute_published());

    // Per `Io::write32`'s contract, an `Err` guarantees no doorbell store reached hardware.
    let (model2, mut transport2) = ready();
    let mut pre_store_write_err = fail_doorbell(model2);
    let mut request2 = bootstrap_request(FALCON_FECS, true);
    assert_eq!(
        transport2.execute(&mut pre_store_write_err, &mut request2),
        Err(NvStatus(0x40))
    );
    assert!(!transport2.last_execute_published());
}

fn command_free(transport: &Transport) -> u32 {
    transport
        .memory
        .as_ref()
        .map(CommandMemory::largest_free_bytes)
        .unwrap_or(0)
}

fn hshub_update() -> [u8; 0x20] {
    let mut rpc = [0u8; 0x20];
    rpc[1] = UNIT_INIT;
    rpc[2] = 0x09;
    rpc
}

fn inject_reply(model: &mut Model, sequence: u8, number: u16) {
    let tail = model.registers[&MSGQ_TAIL];
    let at = (MSGQ_OFFSET + tail * MESSAGE_ELEMENT) as usize;
    model.surface[at..at + MESSAGE_ELEMENT as usize]
        .copy_from_slice(&reply_message(sequence, (1, tail, number, 0, 0, 0, 4)));
    model.registers.insert(MSGQ_HEAD, (tail + 1) % ELEMENTS);
}

fn timed_out_transport() -> (Model, Transport, u32) {
    let (mut model, mut transport) = ready();
    let before = command_free(&transport);
    model.checks = vec![0x65];
    let mut request = bootstrap_request(FALCON_FECS, true);
    assert_eq!(transport.execute(&mut model, &mut request), Ok(TIMEOUT));
    assert_eq!(transport.pending, None);
    (model, transport, before)
}

/// `_nv052441rm` at 0xa06e6a: a 0x65 reply wait cancels the sequence
/// (`_nv028625rm`) and returns 0x65 without marking the transport failed.
#[test]
fn a_reply_timeout_cancels_the_sequence_and_keeps_command_memory() {
    let (_model, transport, before) = timed_out_transport();
    assert!(!transport.has_failed());
    assert!(command_free(&transport) < before);
    assert_eq!(transport.cancelled_offset(1), Some(0x100));
}

/// `_nv052433rm` at 0xa07689: a reply whose sequence is phase 3 runs
/// `_nv028653rm` then `_nv028656rm` and does not copy into the caller's
/// buffer (the waiter already returned).
#[test]
fn a_late_reply_after_timeout_releases_memory_without_copying() {
    let (mut model, mut transport, before) = timed_out_transport();
    inject_reply(&mut model, 1, 1);
    let mut scratch = [0xaau8; 0x18];
    assert_eq!(transport.receive(&mut model, &mut scratch), Ok(()));
    assert!(scratch.iter().all(|byte| *byte == 0xaa));
    assert_eq!(command_free(&transport), before);
    assert_eq!(transport.cancelled_offset(1), None);
}

/// `_nv052461rm` after a timeout: the next post is a new sequence, not
/// `INVALID_STATE`. The HSHUB update (`unit=0x0f, func=9`) is the caller
/// that #428 saw refused.
#[test]
fn hshub_rpc_after_a_timeout_is_not_refused() {
    let (mut model, mut transport, _) = timed_out_transport();
    model.passes = 0;
    model.replies = vec![(2, 1, 2, 0, 0, 0, 4)];
    let mut rpc = hshub_update();
    assert_eq!(transport.execute(&mut model, &mut rpc), Ok(NvStatus::OK));
    assert!(!transport.has_failed());
}

/// A late reply that arrives while a later RPC is waiting must retire the
/// cancelled slot and leave the new request pending until its own reply.
#[test]
fn a_late_reply_during_a_later_wait_does_not_complete_the_new_request() {
    let (mut model, mut transport, before) = timed_out_transport();
    model.passes = 0;
    model.reply_sequence = Some(1);
    model.replies = vec![(1, 1, 1, 0, 0, 0, 4), (2, 2, 2, 0, 0, 0, 4)];
    let mut rpc = hshub_update();
    rpc[4] = 0xaa;
    assert_eq!(transport.execute(&mut model, &mut rpc), Ok(NvStatus::OK));
    assert_eq!(transport.cancelled_offset(1), None);
    assert_eq!(command_free(&transport), before);
    assert_ne!(rpc[4], 0xaa);
}

/// `_nv028648rm` searches from last+1 and skips a non-free slot, so a wrap
/// back onto a cancelled sequence does not reuse it.
#[test]
fn sequence_allocation_skips_a_cancelled_slot() {
    let (mut model, mut transport, _) = timed_out_transport();
    transport.last_sequence = 0;
    model.passes = 0;
    model.replies = vec![(2, 1, 2, 0, 0, 0, 4)];
    let mut rpc = hshub_update();
    assert_eq!(transport.execute(&mut model, &mut rpc), Ok(NvStatus::OK));
    assert_eq!(model.element(1)[0xb], 2);
}

/// A reply byte of 64 or more is not a sequence id. It must be refused as an
/// unknown sequence, not overflow the cancelled-mask shift (overflow checks are
/// on in the kernel build).
#[test]
fn a_reply_with_an_out_of_range_sequence_is_refused_without_overflow() {
    for sequence in [SEQUENCES, 0x7f, 0xff] {
        let (mut model, mut transport, _) = timed_out_transport();
        inject_reply(&mut model, sequence, 1);
        let mut scratch = [0u8; 0x18];
        assert_eq!(
            transport.receive(&mut model, &mut scratch),
            Err(NOT_SUPPORTED),
            "sequence {sequence:#x}"
        );
        assert_eq!(transport.cancelled_offset(1), Some(0x100));
    }
}

/// Stock keeps one slot per sequence id, so every cancelled request's command
/// memory comes back with its late reply however many are outstanding. Nine
/// two-block requests fill a 0x240-byte region; after all nine time out and
/// are answered late the whole region is free again and a request that needs
/// nearly all of it is published.
#[test]
fn every_outstanding_cancellation_releases_its_command_memory() {
    let mut model = Model::new(0);
    let mut transport = Transport::default();
    let fields = BTreeMap::from([("size".to_string(), 0x240)]);
    model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
        .copy_from_slice(&init_message(&fields));
    assert_eq!(transport.receive_init(&mut model), Ok(NvStatus::OK));
    model.registers.insert(MSGQ_HEAD, 1);
    let before = command_free(&transport);
    assert_eq!(before, 0x240);

    for _ in 1..=9u8 {
        model.checks = vec![0x65];
        let mut request = bootstrap_request(FALCON_FECS, true);
        assert_eq!(transport.execute(&mut model, &mut request), Ok(TIMEOUT));
    }
    assert_eq!(command_free(&transport), 0);
    assert_eq!(transport.cancelled_mask, 0x3fe);

    for sequence in 1..=9u8 {
        inject_reply(&mut model, sequence, u16::from(sequence));
        let mut scratch = [0xaau8; 0x18];
        assert_eq!(transport.receive(&mut model, &mut scratch), Ok(()));
        assert!(scratch.iter().all(|byte| *byte == 0xaa));
    }
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(command_free(&transport), before);

    model.passes = 0;
    model.replies = vec![(1, 10, 10, 0, 0, 0, 4)];
    let mut large = [0u8; 0x200];
    large[1] = UNIT_INIT;
    large[2] = 0x09;
    assert_eq!(transport.execute(&mut model, &mut large), Ok(NvStatus::OK));
    assert_eq!(command_free(&transport), before);
}

/// A transport with command memory for more requests than a queue holds.
fn roomy_transport() -> (Model, Transport) {
    let mut model = Model::new(0);
    let mut transport = Transport::default();
    let fields = BTreeMap::from([("size".to_string(), 0x1000)]);
    model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
        .copy_from_slice(&init_message(&fields));
    assert_eq!(transport.receive_init(&mut model), Ok(NvStatus::OK));
    model.registers.insert(MSGQ_HEAD, 1);
    model.registers.insert(HPQ_HEAD, 0);
    (model, transport)
}

/// Posts `count` requests on `queue` that all time out unanswered.
fn leave_unanswered(model: &mut Model, transport: &mut Transport, queue: Queue, count: u32) {
    for nth in 0..count {
        model.checks = vec![0x65];
        let mut request = bootstrap_request(FALCON_FECS, true);
        assert_eq!(
            transport.execute_on(model, queue, &mut request),
            Ok(TIMEOUT),
            "request {nth}"
        );
        assert!(transport.last_execute_published(), "request {nth}");
    }
}

/// `_nv013395rm`: head + 1 at the tail is a full queue. Fifteen commands the
/// PMU has not answered fill it; the sixteenth waits at line 0x4ea, gets the
/// 0x65 and publishes nothing: no element is written, the head stays, and
/// its sequence and command memory are given back.
#[test]
fn a_full_queue_never_overwrites_an_unanswered_command() {
    let (mut model, mut transport) = roomy_transport();
    leave_unanswered(&mut model, &mut transport, Queue::Low, ELEMENTS - 1);
    let surface = model.surface.clone();
    let (free, cancelled) = (command_free(&transport), transport.cancelled_mask);
    assert_eq!(model.registers[&LPQ_HEAD], ELEMENTS - 1);

    for _ in 0..3 {
        model.trace.clear();
        model.checks = vec![0, 0x65];
        let mut request = bootstrap_request(FALCON_FECS, true);
        assert_eq!(transport.execute(&mut model, &mut request), Ok(TIMEOUT));
        assert!(!transport.last_execute_published());
        assert_eq!(model.registers[&LPQ_HEAD], ELEMENTS - 1);
        assert!(
            model.surface == surface,
            "a command element was overwritten"
        );
        assert_eq!(
            model.trace.join(" "),
            "ts:0:0 r:10a804:f r:10a804:f r:10a804:f irq tc:4ea:0 irq tc:4ea:65 irq"
        );
        assert_eq!(command_free(&transport), free);
        assert_eq!(transport.cancelled_mask, cancelled);
        assert_eq!(transport.pending, None);
        assert!(!transport.has_failed());
    }
    // The other queue has its own elements.
    leave_unanswered(&mut model, &mut transport, Queue::High, 1);
}

/// A late reply during the wait for an element frees the oldest one, and the
/// waiting command is published behind the others in the same call.
#[test]
fn a_late_reply_lets_a_command_waiting_on_a_full_queue_through() {
    let (mut model, mut transport) = roomy_transport();
    leave_unanswered(&mut model, &mut transport, Queue::Low, ELEMENTS - 1);
    let oldest = model.element(0).to_vec();
    model.passes = 0;
    model.reply_sequence = Some(1);
    model.replies = vec![(2, 1, 1, 0, 0, 0, 4), (3, 2, 2, 0, 0, 0, 4)];
    let mut rpc = hshub_update();
    assert_eq!(transport.execute(&mut model, &mut rpc), Ok(NvStatus::OK));
    assert_eq!(model.registers[&LPQ_HEAD], 0);
    assert_eq!(model.element(ELEMENTS - 1)[0xb], 16);
    assert!(model.element(0) == oldest);
    assert_eq!(transport.cancelled_offset(1), None);
    // Element 15 is answered, but 1..=14 are not and hold the tail: full.
    model.checks = vec![0x65];
    assert_eq!(transport.execute(&mut model, &mut rpc), Ok(TIMEOUT));
    assert!(!transport.last_execute_published());
}

/// `_nv052001rm`: a request that finds the command memory taken by unanswered
/// commands polls for their late replies (line 0xc3) instead of being refused
/// unseen, so a PMU that answers again is usable again without a teardown.
#[test]
fn a_late_reply_frees_command_memory_for_a_waiting_request() {
    let (mut model, mut transport) = ready();
    let before = command_free(&transport);
    leave_unanswered(&mut model, &mut transport, Queue::Low, before / 0x40);
    assert_eq!(command_free(&transport), 0);
    let head = model.registers[&LPQ_HEAD];

    let mut rpc = hshub_update();
    model.trace.clear();
    model.checks = vec![0, 0x65];
    assert_eq!(transport.execute(&mut model, &mut rpc), Ok(TIMEOUT));
    assert!(!transport.last_execute_published());
    assert_eq!(model.trace.join(" "), "ts:0:0 irq tc:c3:0 irq tc:c3:65 irq");
    assert_eq!(model.registers[&LPQ_HEAD], head);

    model.passes = 0;
    model.reply_sequence = Some(1);
    model.replies = vec![(2, 1, 1, 0, 0, 0, 4), (3, 2, 2, 0, 0, 0, 4)];
    assert_eq!(transport.execute(&mut model, &mut rpc), Ok(NvStatus::OK));
    assert_eq!(model.registers[&LPQ_HEAD], head + 1);
    assert_eq!(transport.cancelled_offset(1), None);
    assert_eq!(command_free(&transport), 0x40);
}

/// `_nv013390rm` moves the tail past free elements only: a reply out of
/// order frees its element but not the older ones in front of it.
#[test]
fn the_oldest_unanswered_command_holds_the_tail() {
    let (mut model, mut transport) = roomy_transport();
    leave_unanswered(&mut model, &mut transport, Queue::Low, ELEMENTS - 1);
    let mut scratch = [0u8; 0x18];
    for sequence in 2..=15u8 {
        inject_reply(&mut model, sequence, u16::from(sequence));
        assert_eq!(transport.receive(&mut model, &mut scratch), Ok(()));
    }
    model.checks = vec![0x65];
    let mut rpc = hshub_update();
    assert_eq!(transport.execute(&mut model, &mut rpc), Ok(TIMEOUT));
    assert!(!transport.last_execute_published());

    inject_reply(&mut model, 1, 1);
    assert_eq!(transport.receive(&mut model, &mut scratch), Ok(()));
    leave_unanswered(&mut model, &mut transport, Queue::Low, ELEMENTS - 1);
}

/// Both queues full, with the ids wrapping past 63: every cancelled sequence
/// keeps its own offset and element, and the late replies free all of them.
#[test]
fn both_full_queues_are_released_by_their_late_replies() {
    let (mut model, mut transport) = roomy_transport();
    let before = command_free(&transport);
    transport.last_sequence = 50;
    for queue in [Queue::High, Queue::Low] {
        leave_unanswered(&mut model, &mut transport, queue, ELEMENTS - 1);
    }
    let order = || (51..SEQUENCES).chain(0..17);
    assert_eq!(order().count() as u32, 2 * (ELEMENTS - 1));
    for (nth, sequence) in order().enumerate() {
        assert_eq!(
            transport.cancelled_offset(sequence),
            Some(0x100 + 0x40 * nth as u16),
            "sequence {sequence}"
        );
    }
    for (nth, sequence) in order().enumerate() {
        inject_reply(&mut model, sequence, nth as u16 + 1);
        let mut scratch = [0xaau8; 0x18];
        assert_eq!(transport.receive(&mut model, &mut scratch), Ok(()));
    }
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(command_free(&transport), before);
    for queue in [Queue::High, Queue::Low] {
        leave_unanswered(&mut model, &mut transport, queue, ELEMENTS - 1);
    }
}

/// A head that is not 0 at set-up (nothing outstanding) is not a full queue.
#[test]
fn a_head_next_to_the_initial_tail_is_not_a_full_queue() {
    let (mut model, mut transport) = roomy_transport();
    model.registers.insert(LPQ_HEAD, ELEMENTS - 1);
    leave_unanswered(&mut model, &mut transport, Queue::Low, ELEMENTS - 1);
    assert_eq!(model.registers[&LPQ_HEAD], ELEMENTS - 2);
    transport.shut_down();
    assert_eq!(transport.elements, [Elements::default(); 2]);
}

/// The reader moves the message tail before it copies the reply, as the
/// original does, so a reply whose copy fails never comes again. The request
/// ends there: nothing stays cancelled for a reply that was already taken.
#[test]
fn a_reply_whose_copy_fails_still_frees_the_request() {
    let (mut model, mut transport) = ready();
    let before = command_free(&transport);
    model.fail_reply_copy = true;
    model.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
    let mut rpc = hshub_update();
    assert_eq!(transport.execute(&mut model, &mut rpc), Err(NvStatus(0x40)));
    assert!(transport.last_execute_published());
    assert_eq!(model.registers[&MSGQ_TAIL], 2);
    assert_eq!(transport.pending, None);
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(command_free(&transport), before);

    model.fail_reply_copy = false;
    assert_eq!(
        execute_taking(&mut model, &mut transport, before),
        NvStatus::OK
    );
    let free = transport.elements[Queue::Low as usize];
    assert_eq!((free.in_use, free.tail), (0, 2));
}

/// When giving the slot back fails too, the caller still gets the status of
/// the copy, which failed first.
#[test]
fn a_failed_reply_copy_is_reported_over_a_failed_retirement() {
    for flags in [0u8, 2] {
        let (mut model, mut transport) = ready();
        let before = command_free(&transport);
        model.fail_reply_copy = true;
        model.fail_head_after_copy = true;
        model.replies = vec![(1, 1, 1, flags, 0, 0, 4)];
        let mut rpc = hshub_update();
        let outcome =
            transport.execute_with_scratch_scoped(&mut model, Queue::Low, &mut rpc, 0, None);
        assert_eq!(
            outcome,
            outcome_of(Err(INVALID_STATE), true, ReplyCopy::None, false)
        );
        assert_eq!(
            classify_pmu_fan_load_reply(outcome, transport.has_failed()),
            PmuFanLoadReply::Uncertain(0x8000_0040)
        );
        assert!(model.reply_copy_failed);
        assert_eq!(command_free(&transport), before);
        assert_eq!(transport.elements[Queue::Low as usize].in_use, 0);
    }

    // Retire failure AFTER a successful `CallerFull` copy still fails closed.
    let (mut model, mut transport) = ready();
    let before = command_free(&transport);
    model.fail_head_after_successful_copy = true;
    model.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
    let mut rpc = hshub_update();
    let outcome = transport.execute_with_scratch_scoped(&mut model, Queue::Low, &mut rpc, 0, None);
    assert_eq!(
        outcome,
        outcome_of(Err(NvStatus(0x999)), true, ReplyCopy::CallerFull, false)
    );
    assert_eq!(
        classify_pmu_fan_load_reply(outcome, transport.has_failed()),
        PmuFanLoadReply::Uncertain(0x8000_0999)
    );
    assert!(model.reply_copy_succeeded);
    assert_eq!(command_free(&transport), before);
}

/// A provider failure inside the wait is an `Err` exit after the doorbell: the
/// PMU may still own the command, so the sequence is cancelled like a 0x65
/// wait (id reserved, command memory kept) and its late reply retires it.
#[test]
fn a_failed_wait_cancels_the_published_sequence() {
    let (model, mut transport) = ready();
    let before = command_free(&transport);
    let mut broken = Broken(model);
    let mut request = bootstrap_request(FALCON_FECS, true);
    assert_eq!(
        run_checked(&mut transport, &mut broken, &mut request),
        (
            outcome_of(Err(NvStatus(0x999)), true, ReplyCopy::None, false),
            PmuFanLoadReply::Uncertain(0x8000_0999),
        )
    );
    assert!(transport.last_execute_published());
    assert_eq!(transport.pending, None);
    assert!(!transport.has_failed());
    assert_eq!(transport.cancelled_offset(1), Some(0x100));
    assert!(command_free(&transport) < before);

    let mut model = broken.0;
    inject_reply(&mut model, 1, 1);
    let mut scratch = [0xaau8; 0x18];
    assert_eq!(transport.receive(&mut model, &mut scratch), Ok(()));
    assert!(scratch.iter().all(|byte| *byte == 0xaa));
    assert_eq!(transport.cancelled_offset(1), None);
    assert_eq!(command_free(&transport), before);
}

/// A message refusal inside the wait (here a reply for an unknown sequence)
/// is the same exit. The refused request stays cancelled, so its late reply
/// during the next RPC is retired instead of failing that RPC too.
#[test]
fn a_refused_message_during_the_wait_cancels_the_published_sequence() {
    let (mut model, mut transport) = ready();
    let before = command_free(&transport);
    model.reply_sequence = Some(5);
    model.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
    let mut request = bootstrap_request(FALCON_FECS, true);
    assert_eq!(
        transport.execute(&mut model, &mut request),
        Err(NOT_SUPPORTED)
    );
    assert_eq!(transport.pending, None);
    assert_eq!(transport.cancelled_offset(1), Some(0x100));

    model.passes = 0;
    model.reply_sequence = Some(1);
    model.replies = vec![(1, 2, 2, 0, 0, 0, 4), (2, 3, 3, 0, 0, 0, 4)];
    let mut rpc = hshub_update();
    rpc[4] = 0xaa;
    assert_eq!(transport.execute(&mut model, &mut rpc), Ok(NvStatus::OK));
    assert_eq!(model.element(1)[0xb], 2);
    assert_ne!(rpc[4], 0xaa);
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(command_free(&transport), before);
}

/// The request's own reply was taken (memory released, slot retired) and a
/// later message of the same pass was refused: nothing is left to cancel.
#[test]
fn a_refusal_after_the_reply_cancels_nothing() {
    let (mut model, mut transport) = ready();
    let before = command_free(&transport);
    model.trailing = 1;
    model.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
    let mut request = bootstrap_request(FALCON_FECS, true);
    let outcome =
        transport.execute_with_scratch_scoped(&mut model, Queue::Low, &mut request, 0, None);
    // The trailing zeroed slot has number 0 != expected 2 before unit 0 refusal.
    assert_eq!(
        outcome,
        outcome_of(Ok(NvStatus::OK), true, ReplyCopy::CallerFull, true)
    );
    assert_eq!(
        classify_pmu_fan_load_reply(outcome, transport.has_failed()),
        PmuFanLoadReply::Uncertain(0x8000_0000)
    );
    assert_eq!(transport.pending, None);
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(command_free(&transport), before);
}

/// Every exit of the post before the queue-head store, in order: the head
/// read, a head index outside the queue, the command element copy, the bus
/// flush, and a doorbell write the provider refused before the store.
const UNPUBLISHED_EXITS: [fn(&mut FailDoorbell); 5] = [
    |io| io.fail_head_read = true,
    |io| {
        io.inner.registers.insert(LPQ_HEAD, ELEMENTS);
    },
    |io| io.fail_surface_write = true,
    |io| io.fail_bus_flush = true,
    |io| io.fail_head_write = true,
];

/// Runs one HSHUB update through each unpublished exit and returns the model.
/// None of them may leave command memory reserved or a sequence cancelled.
fn fail_before_the_doorbell(model: Model, transport: &mut Transport) -> Model {
    let free = command_free(transport);
    let cancelled = transport.cancelled_mask;
    let mut io = FailDoorbell {
        inner: model,
        fail_head_read: false,
        fail_head_write: false,
        fail_surface_write: false,
        fail_bus_flush: false,
    };
    for (exit, arrange) in UNPUBLISHED_EXITS.iter().enumerate() {
        let head = io.inner.registers[&LPQ_HEAD];
        arrange(&mut io);
        let mut rpc = hshub_update();
        let outcome = transport.execute_with_scratch_scoped(&mut io, Queue::Low, &mut rpc, 0, None);
        assert_eq!(
            outcome,
            outcome_of(Err(INVALID_STATE), false, ReplyCopy::None, false),
            "exit {exit}"
        );
        assert_eq!(
            classify_pmu_fan_load_reply(outcome, transport.has_failed()),
            PmuFanLoadReply::Rejected(INVALID_STATE.0),
            "exit {exit}"
        );
        assert!(!transport.last_execute_published(), "exit {exit}");
        assert_eq!(transport.pending, None, "exit {exit}");
        assert_eq!(transport.cancelled_mask, cancelled, "exit {exit}");
        assert_eq!(command_free(transport), free, "exit {exit}");
        io.inner.registers.insert(LPQ_HEAD, head);
        io.fail_head_read = false;
        io.fail_head_write = false;
        io.fail_surface_write = false;
        io.fail_bus_flush = false;
    }
    io.inner
}

/// One request whose command memory is exactly `heap_bytes`, replied to on
/// the first pass.
fn execute_taking(model: &mut Model, transport: &mut Transport, heap_bytes: u32) -> NvStatus {
    let mut rpc = hshub_update();
    let scratch = heap_bytes as usize - rpc.len() - 0x17;
    let tail = model.registers[&MSGQ_TAIL];
    model.passes = 0;
    model.replies = vec![(1, tail, 1, 0, 0, 0, 4)];
    transport
        .execute_with_scratch(model, Queue::Low, &mut rpc, scratch)
        .unwrap()
}

/// A request that fails before the queue-head store was never visible to
/// the PMU and has no pending or cancelled record, so no reply can return
/// its command memory: the post gives it back. The next caller gets the
/// whole heap without a teardown.
#[test]
fn a_request_that_fails_before_the_doorbell_returns_its_command_memory() {
    let (model, mut transport) = ready();
    let before = command_free(&transport);
    assert_eq!(before, 0x200);
    let mut model = fail_before_the_doorbell(model, &mut transport);
    assert_eq!(command_free(&transport), before);
    assert_eq!(
        execute_taking(&mut model, &mut transport, before),
        NvStatus::OK
    );
    assert_eq!(command_free(&transport), before);
}

/// The same exits for a successor admitted after a timeout, which the
/// transport used to refuse before it allocated. The cancelled request keeps
/// its own reservation; the failed successors keep none, so the rest of the
/// heap stays usable and the late reply restores all of it.
#[test]
fn a_successor_that_fails_before_the_doorbell_returns_its_command_memory() {
    let (model, mut transport, before) = timed_out_transport();
    let held = command_free(&transport);
    assert_eq!((before, held), (0x200, 0x1c0));
    let mut model = fail_before_the_doorbell(model, &mut transport);
    assert_eq!(transport.cancelled_offset(1), Some(0x100));
    assert_eq!(command_free(&transport), held);
    assert_eq!(
        execute_taking(&mut model, &mut transport, held),
        NvStatus::OK
    );
    assert_eq!(command_free(&transport), held);

    inject_reply(&mut model, 1, 2);
    let mut scratch = [0xaau8; 0x18];
    assert_eq!(transport.receive(&mut model, &mut scratch), Ok(()));
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(command_free(&transport), before);
}

/// After the queue-head store the PMU may own the command memory: a failure
/// from there on releases nothing, and a request for the whole heap waits for
/// the reply until its own timeout.
#[test]
fn a_failure_after_the_doorbell_keeps_the_command_memory() {
    let (model, mut transport) = ready();
    let before = command_free(&transport);
    let mut broken = Broken(model);
    let mut rpc = hshub_update();
    assert_eq!(
        transport.execute(&mut broken, &mut rpc),
        Err(NvStatus(0x999))
    );
    assert!(transport.last_execute_published());
    assert_eq!(command_free(&transport), before - 0x40);
    assert_eq!(transport.cancelled_offset(1), Some(0x100));

    let mut model = broken.0;
    let mut whole = hshub_update();
    let scratch = before as usize - whole.len() - 0x17;
    model.checks = vec![0x65];
    assert_eq!(
        transport.execute_with_scratch(&mut model, Queue::Low, &mut whole, scratch),
        Ok(TIMEOUT)
    );
    assert!(!transport.last_execute_published());
    assert_eq!(command_free(&transport), before - 0x40);
}

#[test]
fn falcon_halt_evidence_is_separate_from_generic_failed_and_preserves_debt() {
    use self::live_voltage_request as sd36_request;

    let assert_fault_flags = |transport: &Transport, failed: bool, halted: bool| {
        assert_eq!(transport.has_failed(), failed);
        assert_eq!(transport.is_falcon_halted(), halted);
    };
    let init_model = |status| {
        let mut model = Model::new(0);
        model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
            .copy_from_slice(&init_message(&BTreeMap::from([("status".into(), status)])));
        model
    };

    let mut failed = Transport::default();
    assert_fault_flags(&failed, false, false);
    failed.mark_failed();
    assert_fault_flags(&failed, true, false);
    failed.mark_falcon_halted();
    assert_fault_flags(&failed, true, true);
    failed.shut_down();
    assert_fault_flags(&failed, true, true);

    let mut init_failed = Transport::default();
    assert_eq!(
        init_failed.receive_init(&mut init_model(1)),
        Ok(NOT_SUPPORTED)
    );
    assert_fault_flags(&init_failed, true, false);
    init_failed.mark_falcon_halted();
    assert_fault_flags(&init_failed, true, true);

    let assert_sticky_after_shutdown = |transport: &Transport| {
        assert_fault_flags(transport, true, true);
        assert!(transport.has_lost_voltage_authority());
    };
    let (mut io, mut transport) = EventModel::gated();
    let mut request = sd36_request();
    io.inner.checks = vec![0x65];
    assert_eq!(transport.execute(&mut io, &mut request), Ok(TIMEOUT));
    assert!(transport.has_unretired_voltage_set());
    assert_fault_flags(&transport, false, false);

    transport.mark_falcon_halted();
    assert_fault_flags(&transport, true, true);
    assert!(transport.has_unretired_voltage_set());

    // Plain Model catches IRQSTAT reads handled without a trace by EventModel.
    io.inner.trace.clear();
    assert_eq!(
        transport.try_acquire_voltage_set(&mut io.inner),
        Err(INVALID_STATE)
    );
    assert_eq!(
        transport.execute(&mut io.inner, &mut hshub_update()),
        Err(INVALID_STATE)
    );
    assert!(io.inner.trace.is_empty());

    transport.shut_down();
    assert_sticky_after_shutdown(&transport);
    let mut fresh_init = init_model(0);
    assert_eq!(transport.receive_init(&mut fresh_init), Err(INVALID_STATE));
    assert!(fresh_init.trace.is_empty());
    assert_sticky_after_shutdown(&transport);
    transport.mark_falcon_halted();
    assert_sticky_after_shutdown(&transport);
}

#[test]
fn mark_failed_blocks_future_execute_without_consuming_command_memory() {
    let (mut model, mut transport) = ready();
    let before = command_free(&transport);
    assert!(!transport.has_failed());
    transport.mark_failed();
    assert!(transport.has_failed());

    let mut rpc = hshub_update();
    assert_eq!(
        run_checked(&mut transport, &mut model, &mut rpc),
        (
            outcome_of(Err(INVALID_STATE), false, ReplyCopy::None, false),
            PmuFanLoadReply::Rejected(INVALID_STATE.0),
        )
    );
    assert!(!transport.last_execute_published());
    assert_eq!(command_free(&transport), before);
}

/// Wraps `Model` with event delivery and optional `pmu_irq_service` register
/// handling so tests can seed `self.message` with real events and verify both
/// direct `receive` and gated `service` paths.
struct EventModel {
    inner: Model,
    events: Vec<(Option<u32>, u8, u8)>,
    irqstat: u32,
    mailbox0: u32,
    irqsclr_writes: Vec<u32>,
    fail_msgq_head: bool,
    fail_irqsclr: bool,
    halted_calls: u32,
    halted_result: Result<(), NvStatus>,
    auto_pass_when_queued: bool,
}

impl EventModel {
    fn new(inner: Model) -> Self {
        Self {
            inner,
            events: Vec::new(),
            irqstat: pmu_irq_service::BIT_MESSAGE,
            mailbox0: 0,
            irqsclr_writes: Vec::new(),
            fail_msgq_head: false,
            fail_irqsclr: false,
            halted_calls: 0,
            halted_result: Err(NOT_SUPPORTED),
            auto_pass_when_queued: false,
        }
    }

    fn gated() -> (Self, Transport) {
        let (model, mut transport) = ready();
        transport.interrupt_entry = Some(pmu_irq_service::Gate::running(
            pmu_irq_service::STATE_INIT_DONE,
        ));
        let mut io = Self::new(model);
        io.auto_pass_when_queued = true;
        (io, transport)
    }
}

impl Io for EventModel {
    type Timeout = ();
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if self.fail_msgq_head && offset == MSGQ_HEAD {
            return Err(INVALID_STATE);
        }
        match offset {
            pmu_irq_service::IRQSTAT => Ok(self.irqstat),
            pmu_irq_service::IRQMASK => Ok(0x387d),
            pmu_irq_service::IRQDEST => Ok(0x1_0072),
            pmu_irq_service::MAILBOX0 => Ok(self.mailbox0),
            _ => self.inner.read32(offset),
        }
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        match offset {
            pmu_irq_service::IRQSCLR => {
                if self.fail_irqsclr {
                    return Err(INVALID_STATE);
                }
                self.irqsclr_writes.push(value);
                self.irqstat &= !value;
                Ok(())
            }
            pmu_irq_service::IRQSSET => {
                self.irqstat |= value;
                Ok(())
            }
            pmu_irq_service::MAILBOX0 => {
                self.mailbox0 = value;
                Ok(())
            }
            _ => self.inner.write32(offset, value),
        }
    }
    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        self.inner.surface_read(offset, out)
    }
    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        self.inner.surface_write(offset, bytes)
    }
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        self.inner.bus_flush()
    }
    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        self.inner.timeout_start()
    }
    fn timeout_check(&mut self, timeout: &mut (), line: u32) -> Result<NvStatus, NvStatus> {
        self.inner.timeout_check(timeout, line)
    }
    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        if self.auto_pass_when_queued
            && (self.fail_msgq_head
                || self.mailbox0 == pmu_irq_service::MAILBOX_MARKER
                || self.inner.registers[&MSGQ_HEAD] != self.inner.registers[&MSGQ_TAIL])
        {
            return Ok(true);
        }
        self.inner.interrupt_pass()
    }
    fn init_done(&mut self) -> Result<(), NvStatus> {
        self.inner.init_done()
    }
    fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus> {
        self.inner.gpu_section(begin)
    }
    fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus> {
        self.inner.falcon_lookup(falcon)
    }
    fn event_time(&mut self) -> Result<u32, NvStatus> {
        Ok(0x1010)
    }
    fn event(
        &mut self,
        handler: Option<&'static pmu_events::Handler>,
        message: &[u8; MESSAGE_ELEMENT as usize],
    ) -> Result<NvStatus, NvStatus> {
        self.events
            .push((handler.map(|h| h.function), message[5], message[6]));
        Ok(NvStatus::OK)
    }
    fn halted(&mut self) -> Result<(), NvStatus> {
        self.halted_calls += 1;
        self.halted_result
    }
}

fn enqueue_raw(model: &mut Model, raw: &[u8; MESSAGE_ELEMENT as usize]) {
    let head = model.registers[&MSGQ_HEAD];
    let at = (MSGQ_OFFSET + head * MESSAGE_ELEMENT) as usize;
    model.surface[at..at + MESSAGE_ELEMENT as usize].copy_from_slice(raw);
    model.registers.insert(MSGQ_HEAD, (head + 1) % ELEMENTS);
}

fn arm_active_lpq_pending(io: &mut EventModel, transport: &mut Transport, fw_status: u8) {
    let Allocation::Allocated { offset } = transport.memory.as_mut().unwrap().allocate(0x40) else {
        panic!("expected command memory allocation");
    };
    transport.elements[Queue::Low as usize].in_use |= Elements::bit(0);
    io.inner.registers.insert(LPQ_HEAD, 1);
    io.inner.surface[(LPQ_OFFSET + REQUEST_OFFSET + 4) as usize] = 0x00;
    io.inner.surface[(LPQ_OFFSET + REQUEST_OFFSET + 5) as usize] = fw_status;
    transport.pending = Some(Pending {
        slot: Slot {
            queue: Queue::Low,
            index: 0,
            heap_offset: offset as u16,
        },
        sequence: 1,
        bytes: 0x18,
        done: false,
        settled: false,
        reply_copy: ReplyCopy::None,
        fixed_surface: None,
        live_voltage_set: false,
    });
}

/// Ready transport with LPQ seq 1 and HPQ seq 2 both timed out and cancelled.
fn two_cancelled_queues() -> (Model, Transport, u32) {
    let (mut model, mut transport) = ready();
    let before = command_free(&transport);
    model.registers.insert(HPQ_HEAD, 0);
    model.checks = vec![0x65];
    let mut req1 = hshub_update();
    assert_eq!(
        transport.execute_on(&mut model, Queue::Low, &mut req1),
        Ok(TIMEOUT)
    );
    model.checks = vec![0x65];
    let mut req2 = hshub_update();
    assert_eq!(
        transport.execute_on(&mut model, Queue::High, &mut req2),
        Ok(TIMEOUT)
    );
    assert!(transport.cancelled_offset(1).is_some());
    assert!(transport.cancelled_offset(2).is_some());
    (model, transport, before)
}

#[test]
fn truncated_reply_does_not_complete_active_or_retire_cancelled_from_stale_sequence() {
    // 1. Active pending command: stale +0x14 from a preceding 24-byte non-reply
    //    event must never complete an active request when the reply's copied or
    //    declared extent stops short of bytes +0x14..=0x15.
    for &(size, length) in &[
        (7u8, 3u16),
        (16, 12),
        (20, 16),
        (21, 17),
        (24, 1),
        (24, 2),
        (24, 12),
        (24, 16),
        (24, 17),
    ] {
        let (model, mut transport) = ready();
        let before = command_free(&transport);
        let mut io = EventModel::new(model);
        arm_active_lpq_pending(&mut io, &mut transport, 0x00);

        let seed = message_element(0x0f, 24, 20, 0x0f, 5, 1, 0, 1, 0);
        let truncated = message_element(0x0f, size, length, 0x0f, 4, 2, 0, 2, 0);
        let tail_before = io.inner.registers[&MSGQ_TAIL];
        enqueue_raw(&mut io.inner, &seed);
        enqueue_raw(&mut io.inner, &truncated);

        let mut reply_buf = [0xaau8; 0x18];
        assert_eq!(
            transport.receive(&mut io, &mut reply_buf),
            Err(NOT_SUPPORTED),
            "active size={size} length={length}"
        );
        // Only the seeding event was dispatched; reply-class (0xf, 4) never
        // falls through to Io::event even when declared length < 7.
        assert_eq!(io.events, vec![(None, 0x0f, 5)]);
        // MSGQ_TAIL advanced past both the event and the malformed reply.
        assert_eq!(io.inner.registers[&MSGQ_TAIL], (tail_before + 2) % ELEMENTS);
        assert!(matches!(
            transport.pending,
            Some(Pending {
                sequence: 1,
                done: false,
                ..
            })
        ));
        assert!(reply_buf.iter().all(|&b| b == 0xaa));
        assert!(command_free(&transport) < before);

        // Subsequent valid 24-byte reply at the next slot completes cleanly.
        let valid = message_element(0x0f, 24, 20, 0x0f, 4, 1, 0, 3, 0);
        enqueue_raw(&mut io.inner, &valid);
        assert_eq!(transport.receive(&mut io, &mut reply_buf), Ok(()));
        assert!(matches!(
            transport.pending,
            Some(Pending {
                sequence: 1,
                done: true,
                ..
            })
        ));
        assert_eq!(command_free(&transport), before);
    }

    // 2. Two cancelled requests (LPQ seq 1 + HPQ seq 2): a truncated foreign
    //    reply carrying seq 2 after an event carrying stale byte[20] = 1 must
    //    retire NEITHER seq 1 nor seq 2; unrelated events and subsequent valid
    //    replies then retire both cleanly and restore all command memory.
    for &(size, length) in &[
        (7u8, 3u16),
        (16, 12),
        (20, 16),
        (21, 17),
        (24, 1),
        (24, 2),
        (24, 12),
        (24, 16),
        (24, 17),
    ] {
        let (model, mut transport, before) = two_cancelled_queues();
        let free_after_two = command_free(&transport);

        let mut io = EventModel::new(model);
        let tail_before = io.inner.registers[&MSGQ_TAIL];
        enqueue_raw(
            &mut io.inner,
            &message_element(0x0f, 24, 20, 0x0f, 5, 1, 0, 1, 0),
        );
        enqueue_raw(
            &mut io.inner,
            &message_element(0x0f, size, length, 0x0f, 4, 2, 0, 2, 0),
        );
        let mut scratch = [0u8; 0x20];
        assert_eq!(
            transport.receive(&mut io, &mut scratch),
            Err(NOT_SUPPORTED),
            "cancelled size={size} length={length}"
        );
        assert_eq!(io.inner.registers[&MSGQ_TAIL], (tail_before + 2) % ELEMENTS);
        assert_eq!(io.events, vec![(None, 0x0f, 5)]);
        assert!(transport.cancelled_offset(1).is_some());
        assert!(transport.cancelled_offset(2).is_some());
        assert_eq!(command_free(&transport), free_after_two);

        // Unrelated valid event + valid replies for seq 2 then seq 1 retire cleanly.
        enqueue_raw(
            &mut io.inner,
            &message_element(0x03, 24, 20, 0x03, 0, 0, 0, 3, 0),
        );
        enqueue_raw(
            &mut io.inner,
            &message_element(0x0f, 24, 20, 0x0f, 4, 2, 0, 4, 0),
        );
        assert_eq!(transport.receive(&mut io, &mut scratch), Ok(()));
        assert_eq!(io.events, vec![(None, 0x0f, 5), (Some(43072), 0x03, 0)]);
        assert!(transport.cancelled_offset(1).is_some());
        assert!(transport.cancelled_offset(2).is_none());

        enqueue_raw(
            &mut io.inner,
            &message_element(0x0f, 24, 20, 0x0f, 4, 1, 0, 5, 0),
        );
        assert_eq!(transport.receive(&mut io, &mut scratch), Ok(()));
        assert_eq!(transport.cancelled_mask, 0);
        assert_eq!(command_free(&transport), before);
    }

    // 3. Acceptance boundary: size=22/length=18, size=24/length=18, size=24/length=20
    //    all positively cover [20..22] and retire ONLY seq 2, keeping seq 1.
    for &(size, length) in &[(22u8, 18u16), (24, 18), (24, 20)] {
        let (model, mut transport, _) = two_cancelled_queues();
        let mut io = EventModel::new(model);
        enqueue_raw(
            &mut io.inner,
            &message_element(0x0f, 24, 20, 0x0f, 5, 1, 0, 1, 0),
        );
        enqueue_raw(
            &mut io.inner,
            &message_element(0x0f, size, length, 0x0f, 4, 2, 0, 2, 0),
        );
        let mut scratch = [0u8; 0x20];
        assert_eq!(
            transport.receive(&mut io, &mut scratch),
            Ok(()),
            "accepted boundary size={size} length={length}"
        );
        assert!(transport.cancelled_offset(1).is_some());
        assert!(transport.cancelled_offset(2).is_none());
    }
}

#[test]
fn active_reply_flags_matrix_requires_current_coverage_and_preserves_short_copy() {
    for (prev_flags, cur_flags) in [(2u8, 0u8), (0u8, 2u8)] {
        for size in [20u8, 21, 22, 24] {
            for length in [12u16, 16, 17, 18, 20] {
                let (model, mut transport) = ready();
                let before = command_free(&transport);
                let mut io = EventModel::new(model);
                // Firmware wrote status byte 1 (0x56) into the LPQ command element.
                arm_active_lpq_pending(&mut io, &mut transport, 0x01);

                let tail_before = io.inner.registers[&MSGQ_TAIL];
                enqueue_raw(
                    &mut io.inner,
                    &message_element(0x0f, 24, 20, 0x0f, 5, 1, prev_flags, 1, 0),
                );
                enqueue_raw(
                    &mut io.inner,
                    &message_element(0x0f, size, length, 0x0f, 4, 1, cur_flags, 2, 0),
                );

                let mut reply_buf = [0xaau8; 0x18];
                reply_buf[5] = 0xbb;
                let original = reply_buf;
                let res = transport.receive(&mut io, &mut reply_buf);
                let declared = usize::from(length) + 4;
                let taken = usize::from(size).max(4);
                if declared > taken || declared < 22 {
                    assert_eq!(
                        res,
                        Err(NOT_SUPPORTED),
                        "{prev_flags}->{cur_flags} {size}/{length}"
                    );
                    assert_eq!(reply_buf, original);
                    assert!(matches!(
                        transport.pending,
                        Some(Pending { done: false, .. })
                    ));
                    if declared > taken {
                        // The tail stays on the malformed reply.
                        assert_eq!(io.inner.registers[&MSGQ_TAIL], (tail_before + 1) % ELEMENTS);
                    } else {
                        // The tail advances without reading stale prev_flags.
                        assert_eq!(io.inner.registers[&MSGQ_TAIL], (tail_before + 2) % ELEMENTS);
                        assert!(command_free(&transport) < before);
                    }
                } else {
                    // Positive coverage of [20..22]: uses CURRENT cur_flags only.
                    assert_eq!(res, Ok(()), "{prev_flags}->{cur_flags} {size}/{length}");
                    assert_eq!(io.inner.registers[&MSGQ_TAIL], (tail_before + 2) % ELEMENTS);
                    assert!(matches!(
                        transport.pending,
                        Some(Pending { done: true, .. })
                    ));
                    assert_eq!(command_free(&transport), before);
                    if cur_flags & 2 != 0 {
                        // Genuine flags&2 private 16-byte copy keeps caller bytes.
                        assert_eq!(reply_buf, original);
                    } else {
                        // Full copy overwrites caller buffer with firmware status byte 1.
                        assert_eq!(reply_buf[5], 0x01);
                        assert_eq!(firmware_status(reply_buf[5]), NvStatus(0x56));
                    }
                }
            }
        }
    }
}

#[test]
fn retained_reply_short_frames_refuse_without_irqsclr_and_controls_preserve_policy() {
    let gate = pmu_irq_service::Gate::running(pmu_irq_service::STATE_INIT_DONE);

    let service_after_reply = |second: &[u8; MESSAGE_ELEMENT as usize]| {
        let (model, mut transport) = ready();
        let mut io = EventModel::new(model);
        arm_active_lpq_pending(&mut io, &mut transport, 0x00);

        let tail_before = io.inner.registers[&MSGQ_TAIL];
        enqueue_raw(
            &mut io.inner,
            &message_element(0x0f, 24, 20, 0x0f, 4, 1, 0, 1, 0),
        );
        enqueue_raw(&mut io.inner, second);
        let mut reply_buf = [0u8; 0x18];
        let result = pmu_irq_service::service(&mut io, &mut transport, &gate, &mut reply_buf);
        assert_eq!(io.inner.registers[&MSGQ_TAIL], (tail_before + 2) % ELEMENTS);
        (io, result)
    };

    // 1. Gated service: valid seq 1 reply followed in the same pass by size
    //    4/0, 5/1, or 6/2 (b5=0x0f) keeps retained reply class (0x0f, 4) and
    //    must refuse with NOT_SUPPORTED after advancing MSGQ_TAIL, with ZERO
    //    synthetic events and ZERO IRQSCLR writes.
    for &(size, length, b5) in &[(4u8, 0u16, 0x03u8), (5, 1, 0x03), (6, 2, 0x0f)] {
        let (io, result) =
            service_after_reply(&message_element(0x03, size, length, b5, 0, 0, 0, 2, 0));
        assert_eq!(
            result,
            Err(NOT_SUPPORTED),
            "gated post-reply size={size}/{length}"
        );
        assert!(io.events.is_empty());
        assert!(io.irqsclr_writes.is_empty());
    }

    // 2. Gated service controls: valid seq 1 reply followed by a real non-reply
    //    event (7/3 b5=0x0f b6=0, 24/20 b5=0x0f b6=0, or 6/2 b5=3) overwrites
    //    the retained class, dispatches as event, and writes IRQSCLR = BIT_MESSAGE.
    for &(size, length, b5, b6) in &[(7u8, 3u16, 0x0fu8, 0u8), (24, 20, 0x0f, 0), (6, 2, 0x03, 0)] {
        let (io, result) =
            service_after_reply(&message_element(0x03, size, length, b5, b6, 0, 0, 2, 0));
        assert!(result.is_ok(), "gated control size={size}/{length}");
        assert_eq!(io.events.len(), 1);
        assert_eq!(io.irqsclr_writes, vec![pmu_irq_service::BIT_MESSAGE]);
    }

    // 3. Re-cancelled seq 1 after a prior real reply: size 4/0, 5/1, 6/2 (b5=0x0f)
    //    never retires seq 1 and emits no synthetic event.
    for &(size, length, b5) in &[(4u8, 0u16, 0x03u8), (5, 1, 0x03), (6, 2, 0x0f)] {
        let (model, mut transport) = ready();
        let mut io = EventModel::new(model);
        let mut rpc = hshub_update();
        io.inner.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
        assert_eq!(transport.execute(&mut io, &mut rpc), Ok(NvStatus::OK));

        transport.last_sequence = 0;
        io.inner.replies.clear();
        io.inner.checks = vec![0x65];
        let mut rpc2 = hshub_update();
        assert_eq!(transport.execute(&mut io, &mut rpc2), Ok(TIMEOUT));
        assert!(transport.cancelled_offset(1).is_some());

        enqueue_raw(
            &mut io.inner,
            &message_element(0x03, size, length, b5, 0, 0, 0, 2, 0),
        );
        let mut scratch = [0u8; 0x20];
        assert_eq!(
            transport.receive(&mut io, &mut scratch),
            Err(NOT_SUPPORTED),
            "post-reply short size={size}/{length}"
        );
        assert!(io.events.is_empty());
        assert!(transport.cancelled_offset(1).is_some());
    }

    // 4. Header-only (size=4, length=0) after a non-reply event stays accepted
    //    as an event and writes IRQSCLR.
    let (model, mut transport) = ready();
    let mut io = EventModel::new(model);
    enqueue_raw(
        &mut io.inner,
        &message_element(0x03, 24, 20, 0x03, 0, 0, 0, 1, 0),
    );
    enqueue_raw(
        &mut io.inner,
        &message_element(0x03, 4, 0, 0x0f, 4, 0, 0, 2, 0),
    );
    let mut scratch = [0u8; 0x18];
    assert!(pmu_irq_service::service(&mut io, &mut transport, &gate, &mut scratch).is_ok());
    assert_eq!(io.events.len(), 2);
    assert_eq!(io.irqsclr_writes, vec![pmu_irq_service::BIT_MESSAGE]);

    // 5. Valid 24-byte reply with irregular checksum and message number still
    //    increments `irregular_messages` and retires cleanly (policy unchanged).
    let (mut model, mut transport, before) = timed_out_transport();
    let irregular = message_element(0x0f, 24, 20, 0x0f, 4, 1, 0, 99, 1);
    enqueue_raw(&mut model, &irregular);
    let mut scratch = [0xaau8; 0x18];
    assert_eq!(transport.receive(&mut model, &mut scratch), Ok(()));
    assert_eq!(transport.irregular_messages, 1);
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(command_free(&transport), before);

    // 6. Valid short-length event (size=24, length=1, b5=3, b6=0) still
    //    dispatches to its event handler cleanly.
    let (model, mut transport) = ready();
    let mut io = EventModel::new(model);
    enqueue_raw(
        &mut io.inner,
        &message_element(0x03, 24, 1, 0x03, 0, 0, 0, 1, 0),
    );
    let mut scratch = [0u8; 0x18];
    assert_eq!(transport.receive(&mut io, &mut scratch), Ok(()));
    assert_eq!(io.events, vec![(Some(43072), 0x03, 0)]);
}

fn volt_rail_status_rpc() -> [u8; crate::gpu::pmu_volt::RPC_SIZE_BOARDOBJGRP_CMD] {
    crate::gpu::pmu_volt::build_volt_boardobjgrp_get_status_rpc(
        crate::gpu::pmu_volt::CLASS_VOLT_RAIL,
    )
}

fn rail_set_request() -> [u8; crate::gpu::pmu_volt::RPC_SIZE_BOARDOBJGRP_CMD] {
    use crate::gpu::pmu_volt as volt;
    volt::build_volt_boardobjgrp_set_rpc(volt::CLASS_VOLT_RAIL)
}

fn timeout_rail_set(io: &mut Model, transport: &mut Transport) {
    io.checks = vec![TIMEOUT.0];
    assert_eq!(
        transport.execute_with_scratch_for_fixed_surface(
            io,
            Queue::Low,
            &mut rail_set_request(),
            crate::gpu::pmu_volt::VOLT_RAIL_ENTRY_BYTES,
            FixedSurface::VoltRailSet,
        ),
        Ok(TIMEOUT)
    );
}

#[test]
fn rail_set_refuses_unexpected_reply_numbers_before_completion_or_release() {
    use crate::gpu::pmu_volt::{VOLT_RAIL_ENTRY_BYTES, VOLT_RAIL_STATUS_ENTRY_BYTES};

    let (mut io, mut transport) = EventModel::gated();
    let rail = FixedSurface::VoltRailSet;
    let status = FixedSurface::VoltRailStatus;
    let before = command_free(&transport);
    io.inner.checks = vec![TIMEOUT.0];
    assert_eq!(
        transport.execute_with_scratch_for_fixed_surface(
            &mut io.inner,
            Queue::Low,
            &mut volt_rail_status_rpc(),
            VOLT_RAIL_STATUS_ENTRY_BYTES,
            status,
        ),
        Ok(TIMEOUT)
    );
    assert_eq!(transport.fixed_surface_owner(status), Some(1));
    let status_held = command_free(&transport);

    transport.irregular_messages = u32::MAX;
    let mut request = rail_set_request();
    let mut published = request;
    published[4] = STATUS_PRESET;
    io.inner.replies = vec![(io.inner.passes + 1, 1, 9, 0, 0, 0, 4)];
    assert_eq!(
        transport.execute_with_scratch_outcome(
            &mut io,
            Queue::Low,
            &mut request,
            VOLT_RAIL_ENTRY_BYTES,
            Some(rail),
        ),
        outcome_of(Err(INVALID_STATE), true, ReplyCopy::None, true)
    );
    assert_eq!(request, published);
    assert_eq!(transport.fixed_surface_owner(rail), Some(2));
    assert_eq!(transport.fixed_surface_owner(status), Some(1));
    let held = command_free(&transport);
    assert!(held < status_held);
    enqueue_raw(&mut io.inner, &reply_message(2, (0, 0, 11, 0, 0, 0, 4)));
    io.irqstat = pmu_irq_service::BIT_MESSAGE;
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut io, rail),
        Err(INVALID_STATE)
    );
    assert!(io.irqsclr_writes.is_empty());
    assert_eq!(transport.fixed_surface_owner(rail), Some(2));
    assert_eq!(transport.cancelled_mask, (1 << 1) | (1 << 2));
    assert_eq!(command_free(&transport), held);
    // Even while rail SET is busy, the raw FAN_LOAD admission check runs first.
    let trace_len = io.inner.trace.len();
    let original = build_pmu_fan_load_rpc(true);
    let mut fan = original;
    assert_eq!(
        transport.execute_with_scratch_outcome(&mut io, Queue::Low, &mut fan, 0x40, Some(rail)),
        outcome_of(Err(NOT_SUPPORTED), false, ReplyCopy::None, false)
    );
    assert_eq!(fan, original);
    assert_eq!(io.inner.trace.len(), trace_len);
    inject_reply(&mut io.inner, 2, 12);
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut io, rail),
        Ok(NvStatus::OK)
    );
    assert!(!transport.is_fixed_surface_held(rail));
    assert_eq!(transport.fixed_surface_owner(status), Some(1));
    assert_eq!(command_free(&transport), status_held);
    inject_reply(&mut io.inner, 1, 13);
    assert_eq!(transport.receive(&mut io, &mut []), Ok(()));
    assert_eq!(command_free(&transport), before);
}

#[test]
fn detach_wait_drains_corrupt_late_rail_set_at_expiry() {
    let (mut io, mut transport) = EventModel::gated();
    let rail = FixedSurface::VoltRailSet;
    timeout_rail_set(&mut io.inner, &mut transport);
    transport.detach_pending = true;
    // Hide DETACHED until the final pass publishes the preceding corrupt frame.
    io.inner.registers.insert(MSGQ_HEAD, 2);
    enqueue_raw(&mut io.inner, &reply_message(0, (0, 0, 2, 0, 0, 0, 1)));
    io.inner.registers.insert(MSGQ_HEAD, 1);
    io.inner.trailing = 1;
    io.inner.reply_sequence = Some(1);
    io.inner.replies = vec![(io.inner.passes + 2, 1, 1, 0, 0, 1, 4)];
    io.inner.checks = vec![TIMEOUT.0];
    assert_eq!(
        transport.wait(&mut io, REPLY_CHECK_LINE, &mut [], |t| !t.detach_pending),
        Ok(NvStatus::OK)
    );
    assert!(io.inner.checks.is_empty());
    assert_eq!(io.irqsclr_writes, [pmu_irq_service::BIT_MESSAGE]);
    assert_eq!(transport.fixed_surface_owner(rail), Some(1));
    io.inner.checks = vec![NOT_SUPPORTED.0];
    assert_eq!(
        transport.wait(&mut io, REPLY_CHECK_LINE, &mut [], |_| false),
        Err(NOT_SUPPORTED)
    );
    enqueue_raw(&mut io.inner, &reply_message(1, (0, 0, 3, 0, 0, 1, 4)));
    assert_eq!(transport.receive(&mut io, &mut []), Err(INVALID_STATE));
    assert_eq!(transport.fixed_surface_owner(rail), Some(1));

    io.inner.fail_head_after_successful_copy = true;
    io.inner.reply_copy_succeeded = true;
    inject_reply(&mut io.inner, 1, 4);
    assert_eq!(transport.receive(&mut io, &mut []), Err(NvStatus(0x999)));
    assert_eq!(transport.cancelled_offset(1), None);
    assert!(transport.sequence_in_use(1));
    assert_eq!(transport.fixed_surface_owner(rail), Some(1));
    transport.shut_down();
    assert!(transport.has_lost_voltage_authority());
}

fn live_voltage_request() -> [u8; crate::gpu::pmu_volt::RPC_SIZE_VOLT_SET_VOLTAGE] {
    use crate::gpu::pmu_volt as volt;
    let mut rpc = [0; volt::RPC_SIZE_VOLT_SET_VOLTAGE];
    volt::init_volt_set_voltage_rpc(&mut rpc, volt::VOLT_CLIENT_PERF_CORE_VF_SEQ, 0, 800_000);
    rpc
}

fn timeout_live_voltage(io: &mut Model, transport: &mut Transport) {
    io.checks = vec![TIMEOUT.0];
    assert_eq!(
        transport.execute_with_scratch_outcome(
            io,
            Queue::Low,
            &mut live_voltage_request(),
            0,
            None
        ),
        outcome_of(Ok(TIMEOUT), true, ReplyCopy::None, false)
    );
}

#[test]
fn live_voltage_refuses_checksum_only_corruption_across_message_number_wrap() {
    let (mut io, mut transport) = ready();
    transport.next_number = u16::MAX;
    transport.irregular_messages = u32::MAX;
    let before = command_free(&transport);
    let mut request = live_voltage_request();
    let mut published = request;
    published[4] = STATUS_PRESET;
    io.replies = vec![(1, 1, u16::MAX, 0, 0, 1, 4)];
    assert_eq!(
        transport.execute_with_scratch_outcome(&mut io, Queue::Low, &mut request, 0, None),
        outcome_of(Err(INVALID_STATE), true, ReplyCopy::None, true)
    );
    assert_eq!(request, published);
    let held = command_free(&transport);
    assert!(held < before);
    enqueue_raw(&mut io, &reply_message(1, (0, 0, 0, 0, 0, 1, 4)));
    assert_eq!(transport.receive(&mut io, &mut []), Err(INVALID_STATE));
    assert_eq!(transport.cancelled_mask, 1 << 1);
    assert!(transport.has_unretired_voltage_set());
    assert_eq!(command_free(&transport), held);
    inject_reply(&mut io, 1, 1);
    assert_eq!(transport.receive(&mut io, &mut []), Ok(()));
    assert!(!transport.has_unretired_voltage_set());
    assert_eq!(command_free(&transport), before);
}

#[test]
fn live_voltage_late_retirement_releases_only_the_cleanly_retired_sequence() {
    let (mut io, mut transport) = roomy_transport();
    let rail = FixedSurface::VoltRailSet;
    let before = command_free(&transport);
    transport.last_sequence = 62;
    timeout_live_voltage(&mut io, &mut transport);
    timeout_rail_set(&mut io, &mut transport);
    timeout_live_voltage(&mut io, &mut transport);
    assert_eq!(transport.cancelled_volt_set_mask, (1 << 63) | (1 << 1));
    assert_eq!(transport.fixed_surface_owner(rail), Some(0));
    inject_reply(&mut io, 1, 1);
    assert_eq!(transport.receive(&mut io, &mut []), Ok(()));
    assert_eq!(transport.cancelled_volt_set_mask, 1 << 63);
    assert_eq!(transport.fixed_surface_owner(rail), Some(0));

    io.fail_head_after_successful_copy = true;
    io.reply_copy_succeeded = true;
    for (seq, number) in [(63, 2), (0, 3)] {
        inject_reply(&mut io, seq, number);
        assert_eq!(transport.receive(&mut io, &mut []), Err(NvStatus(0x999)));
        assert_eq!(transport.cancelled_offset(seq), None);
        assert!(transport.sequence_in_use(seq));
    }
    io.fail_head_after_successful_copy = false;
    inject_reply(&mut io, 0, 4);
    assert_eq!(transport.receive(&mut io, &mut []), Err(NOT_SUPPORTED));
    assert_eq!(command_free(&transport), before);
    transport.last_sequence = 62;
    assert_eq!(transport.next_sequence(), Some(1));
    assert!(transport.has_unretired_voltage_set() && transport.is_fixed_surface_held(rail));
    transport.shut_down();
    assert!(!transport.has_unretired_voltage_set() && !transport.is_fixed_surface_held(rail));
    assert!(transport.has_lost_voltage_authority());
}

#[test]
fn execute_drains_corrupt_late_live_voltage_with_irregular_evidence() {
    let (mut io, mut transport) = EventModel::gated();
    timeout_live_voltage(&mut io.inner, &mut transport);
    let held = command_free(&transport);
    enqueue_raw(&mut io.inner, &reply_message(1, (0, 0, 9, 0, 0, 1, 4)));
    enqueue_raw(
        &mut io.inner,
        &message_element(0x03, 24, 20, 0x03, 0, 0, 0, 2, 0),
    );
    enqueue_raw(&mut io.inner, &reply_message(2, (0, 0, 3, 0, 0, 0, 4)));
    io.irqstat = pmu_irq_service::BIT_MESSAGE;
    let outcome = transport.execute_outcome(&mut io, &mut live_voltage_request());
    assert_eq!(
        outcome,
        outcome_of(Ok(NvStatus::OK), true, ReplyCopy::CallerFull, true)
    );
    assert_eq!(
        classify_pmu_fan_load_reply(outcome, transport.has_failed()),
        PmuFanLoadReply::Uncertain(0x8000_0000)
    );
    assert_eq!(transport.irregular_messages, 1);
    assert_eq!(transport.cancelled_mask, 1 << 1);
    assert!(transport.has_unretired_voltage_set());
    assert_eq!(command_free(&transport), held);
}

#[test]
fn combined_voltage_acquire_waits_one_pass_for_each_remaining_owner() {
    let (mut io, mut transport) = EventModel::gated();
    let rail = FixedSurface::VoltRailSet;
    assert_eq!(transport.try_acquire_voltage_set(&mut io), Ok(NvStatus::OK));
    assert_eq!(io.inner.passes, 0);
    timeout_live_voltage(&mut io.inner, &mut transport);
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut io, rail),
        Ok(NvStatus::OK)
    );
    io.inner.trace.clear();
    assert_eq!(transport.try_acquire_voltage_set(&mut io), Ok(STATE_IN_USE));
    assert_eq!(io.inner.trace, ["irq"]);

    timeout_rail_set(&mut io.inner, &mut transport);
    let passes = io.inner.passes;
    enqueue_raw(&mut io.inner, &reply_message(1, (0, 0, 1, 0, 0, 1, 4)));
    io.irqstat = pmu_irq_service::BIT_MESSAGE;
    assert_eq!(
        transport.try_acquire_voltage_set(&mut io),
        Err(INVALID_STATE)
    );
    assert_eq!(transport.cancelled_mask, 0b110);
    for (seq, status, owner) in [(1, STATE_IN_USE, Some(2)), (2, NvStatus::OK, None)] {
        inject_reply(&mut io.inner, seq, u16::from(seq) + 1);
        io.irqstat = pmu_irq_service::BIT_MESSAGE;
        assert_eq!(transport.try_acquire_voltage_set(&mut io), Ok(status));
        assert_eq!(transport.fixed_surface_owner(rail), owner);
        assert!(!transport.has_unretired_voltage_set());
    }
    assert_eq!(io.irqsclr_writes, [pmu_irq_service::BIT_MESSAGE; 2]);
    assert_eq!(io.inner.passes, passes);
    assert_eq!(io.inner.published_lpq.len(), 2);
    assert!(!transport.has_unretired_voltage_mutation_or_rail_set());
    assert_eq!(transport.cancelled_mask, 0);
}

#[test]
fn voltage_authority_lost_on_dirty_shutdown_stays_lost_on_same_transport() {
    use crate::gpu::pmu_volt::{build_volt_rail_get_voltage_rpc, VOLT_RAIL_ENTRY_BYTES};
    use FixedSurface as Fs;

    // None uses real cancelled commands. Some marks the modeled active command done or pending.
    for (live, group, pending_done) in [
        (false, false, None),
        (true, false, None),
        (false, true, None),
        (true, true, None),
        (true, false, Some(false)),
        (false, true, Some(false)),
        (true, false, Some(true)),
    ] {
        let (mut model, mut transport) = roomy_transport();
        leave_unanswered(&mut model, &mut transport, Queue::High, 1);
        if let Some(done) = pending_done {
            let mut io = EventModel::new(model);
            arm_active_lpq_pending(&mut io, &mut transport, 0);
            let pending = transport.pending.as_mut().unwrap();
            pending.sequence = 2;
            pending.live_voltage_set = live;
            pending.fixed_surface = group.then_some(Fs::VoltRailSet);
            pending.done = done;
            model = io.inner;
        } else {
            if live {
                timeout_live_voltage(&mut model, &mut transport);
            }
            if group {
                timeout_rail_set(&mut model, &mut transport);
            }
        }
        let lost = (live || group) && pending_done != Some(true);
        let want = if lost {
            Err(INVALID_STATE)
        } else {
            Ok(NvStatus::OK)
        };
        assert!(!transport.has_lost_voltage_authority());
        for number in 1..=2 {
            transport.shut_down();
            assert_eq!(transport.cancelled_mask, 0);
            assert_eq!(transport.pending, None);
            assert_eq!(transport.fixed_surface_owners, u128::MAX);
            assert!(!transport.has_unretired_voltage_set() && !transport.has_failed());
            assert_eq!(transport.has_lost_voltage_authority(), lost);
            assert_eq!(
                transport.try_acquire_voltage_set(&mut model),
                if lost { want } else { Ok(NOT_READY) }
            );

            (model, _) = ready();
            model.registers.insert(MSGQ_TAIL, 0);
            assert_eq!(transport.receive_init(&mut model), Ok(NvStatus::OK));
            model.trace.clear();
            assert_eq!(transport.try_acquire_voltage_set(&mut model), want);
            assert_eq!(
                transport.try_acquire_fixed_surface(&mut model, Fs::VoltRailSet),
                want
            );
            for surface in Fs::RELEASE_BEFORE_RETIRE
                .into_iter()
                .chain([Fs::VoltRailStatus])
            {
                assert_eq!(
                    transport.try_acquire_fixed_surface(&mut model, surface),
                    Ok(NvStatus::OK)
                );
            }
            // The power reads need no voltage authority.
            assert_eq!(transport.try_settle_timeouts(&mut model), Ok(NvStatus::OK));
            let rejected = outcome_of(Err(INVALID_STATE), false, ReplyCopy::None, false);
            if lost {
                assert_eq!(
                    transport.execute_outcome(&mut model, &mut live_voltage_request()),
                    rejected
                );
                assert_eq!(
                    transport.execute_with_scratch_outcome(
                        &mut model,
                        Queue::Low,
                        &mut rail_set_request(),
                        VOLT_RAIL_ENTRY_BYTES,
                        Some(Fs::VoltRailSet)
                    ),
                    rejected
                );
            }
            let mut raw = build_pmu_fan_load_rpc(true);
            assert_eq!(
                transport.execute_outcome(&mut model, &mut raw),
                outcome_of(Err(NOT_SUPPORTED), false, ReplyCopy::None, false)
            );
            assert_eq!(raw, build_pmu_fan_load_rpc(true));
            assert!(model.trace.is_empty() && model.published_lpq.is_empty());
            model.replies = vec![(1, 1, number, 0, 0, 0, 4)];
            assert_eq!(
                transport.execute_outcome(&mut model, &mut build_volt_rail_get_voltage_rpc(0)),
                outcome_of(Ok(NvStatus::OK), true, ReplyCopy::CallerFull, false)
            );
        }
    }
}

/// Fixed-surface ownership attaches strictly at `cancel_published`: answered
/// firmware errors (including 4/0x13 mapped to 0x65), pre-publication failures
/// (queue/heap full, doorbell/flush/copy errors), and post-reply errors
/// (reply copy, ack, mixed HALT callback, trailing refusal) never hold it.
#[test]
fn fixed_surface_attaches_only_on_actual_cancellation() {
    let surface = FixedSurface::VoltRailStatus;
    let scratch = crate::gpu::pmu_volt::VOLT_RAIL_STATUS_ENTRY_BYTES;

    // 1) Normal OK, short copy, and answered firmware statuses (1 -> 0x56, 4/0x13 -> 0x65).
    for (flags, fw_status, expected, copy) in [
        (0u8, 0u8, NvStatus::OK, ReplyCopy::CallerFull),
        (2, 1, NvStatus::OK, ReplyCopy::PrivateShort),
        (0, 1, NOT_SUPPORTED, ReplyCopy::CallerFull),
        (0, 4, TIMEOUT, ReplyCopy::CallerFull),
        (0, 0x13, TIMEOUT, ReplyCopy::CallerFull),
    ] {
        let (mut model, mut transport) = ready();
        model.replies = vec![(1, 1, 1, flags, fw_status, 0, 4)];
        let mut rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_scoped(
                &mut model,
                Queue::Low,
                &mut rpc,
                scratch,
                Some(surface),
            ),
            outcome_of(Ok(expected), true, copy, false),
            "flags={flags} fw_status={fw_status:#x}"
        );
        assert!(transport.last_execute_published());
        assert_eq!(transport.cancelled_mask, 0);
        assert!(!transport.is_fixed_surface_held(surface));
    }

    // 2) Pre-publication failures (all 5 unpublished exits + full LPQ + full heap).
    for (exit, arrange) in UNPUBLISHED_EXITS.iter().enumerate() {
        let (model, mut transport) = ready();
        let mut io = FailDoorbell {
            inner: model,
            fail_head_read: false,
            fail_head_write: false,
            fail_surface_write: false,
            fail_bus_flush: false,
        };
        arrange(&mut io);
        let mut rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut io,
                Queue::Low,
                &mut rpc,
                scratch,
                surface,
            ),
            Err(INVALID_STATE),
            "unpublished exit {exit}"
        );
        assert!(!transport.last_execute_published(), "exit {exit}");
        assert!(!transport.is_fixed_surface_held(surface), "exit {exit}");
    }

    // Full LPQ (QUEUE_CHECK_LINE -> Ok(TIMEOUT), !published) and full heap (MEMORY_CHECK_LINE).
    {
        let (mut model, mut transport) = roomy_transport();
        leave_unanswered(&mut model, &mut transport, Queue::Low, ELEMENTS - 1);
        model.checks = vec![0x65];
        let mut rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut model,
                Queue::Low,
                &mut rpc,
                scratch,
                surface,
            ),
            Ok(TIMEOUT)
        );
        assert!(!transport.last_execute_published());
        assert!(!transport.is_fixed_surface_held(surface));
    }
    {
        let (mut model, mut transport) = ready();
        let before = command_free(&transport);
        leave_unanswered(&mut model, &mut transport, Queue::Low, before / 0x40);
        model.checks = vec![0x65];
        let mut rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut model,
                Queue::Low,
                &mut rpc,
                scratch,
                surface,
            ),
            Ok(TIMEOUT)
        );
        assert!(!transport.last_execute_published());
        assert!(!transport.is_fixed_surface_held(surface));
    }

    // 3) Post-reply errors: reply copy fail, trailing refusal, IRQSCLR fail, mixed HALT.
    {
        let (mut model, mut transport) = ready();
        model.fail_reply_copy = true;
        model.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
        let mut rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut model,
                Queue::Low,
                &mut rpc,
                scratch,
                surface,
            ),
            Err(INVALID_STATE)
        );
        assert!(transport.last_execute_published());
        assert_eq!(transport.cancelled_mask, 0);
        assert!(!transport.is_fixed_surface_held(surface));
    }
    {
        let (mut model, mut transport) = ready();
        model.trailing = 1;
        model.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
        let mut rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut model,
                Queue::Low,
                &mut rpc,
                scratch,
                surface,
            ),
            Ok(NvStatus::OK)
        );
        assert_eq!(transport.cancelled_mask, 0);
        assert!(!transport.is_fixed_surface_held(surface));
    }
    for mixed_halt in [false, true] {
        let (mut gated, mut transport) = EventModel::gated();
        gated.inner.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
        if mixed_halt {
            gated.irqstat = pmu_irq_service::BIT_MESSAGE | pmu_irq_service::BIT_HALT;
        } else {
            gated.fail_irqsclr = true;
        }
        let mut rpc = volt_rail_status_rpc();
        let err = if mixed_halt {
            NOT_SUPPORTED
        } else {
            INVALID_STATE
        };
        let outcome = transport.execute_with_scratch_scoped(
            &mut gated,
            Queue::Low,
            &mut rpc,
            scratch,
            Some(surface),
        );
        assert_eq!(
            outcome,
            outcome_of(Err(err), true, ReplyCopy::CallerFull, false)
        );
        assert_eq!(
            classify_pmu_fan_load_reply(outcome, transport.has_failed()),
            PmuFanLoadReply::Uncertain(0x8000_0000 | err.0)
        );
        assert!(transport.last_execute_published());
        assert_eq!(transport.cancelled_mask, 0);
        assert!(!transport.is_fixed_surface_held(surface));
        assert!(!transport.has_failed());
    }

    // 4) Actual cancellations: reply timeout, pre-reply provider Err, unknown-seq refusal.
    {
        let (mut model, mut transport) = ready();
        model.checks = vec![0x65];
        let mut rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_scoped(
                &mut model,
                Queue::Low,
                &mut rpc,
                scratch,
                Some(surface),
            ),
            outcome_of(Ok(TIMEOUT), true, ReplyCopy::None, false)
        );
        assert!(transport.last_execute_published());
        assert_eq!(transport.cancelled_mask, 2);
        assert_eq!(transport.fixed_surface_owner(surface), Some(1));
        assert!(transport.is_fixed_surface_held(surface));
        assert_eq!(
            transport.execute_with_scratch_scoped(
                &mut model,
                Queue::Low,
                &mut rpc,
                scratch,
                Some(surface),
            ),
            outcome_of(Ok(STATE_IN_USE), false, ReplyCopy::None, false)
        );
        assert!(!transport.last_execute_published());
    }
    {
        let (model, mut transport) = ready();
        let mut broken = Broken(model);
        let mut rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut broken,
                Queue::Low,
                &mut rpc,
                scratch,
                surface,
            ),
            Err(NvStatus(0x999))
        );
        assert!(transport.last_execute_published());
        assert_eq!(transport.fixed_surface_owner(surface), Some(1));
        assert!(transport.is_fixed_surface_held(surface));
    }
    {
        let (mut gated, mut transport) = EventModel::gated();
        gated.fail_msgq_head = true;
        let mut rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut gated,
                Queue::Low,
                &mut rpc,
                scratch,
                surface,
            ),
            Err(INVALID_STATE)
        );
        assert!(transport.last_execute_published());
        assert_eq!(transport.fixed_surface_owner(surface), Some(1));
        assert!(transport.is_fixed_surface_held(surface));
    }
}

/// `try_acquire_fixed_surface` performs zero I/O when free, blocks with
/// `STATE_IN_USE` while held with no reply or marker, preserves ownership on
/// pre-retire service failure, retires via one bounded pass when a late reply
/// is queued, and defense-in-depth refuses direct re-execution while held.
#[test]
fn fixed_surface_acquire_and_bounded_service_behavior() {
    let surface = FixedSurface::VoltRailStatus;
    let scratch = crate::gpu::pmu_volt::VOLT_RAIL_STATUS_ENTRY_BYTES;

    // Unready transport -> Ok(NOT_READY), zero IO.
    let mut unready_model = Model::new(0);
    let mut unready = Transport::default();
    assert_eq!(
        unready.try_acquire_fixed_surface(&mut unready_model, surface),
        Ok(NOT_READY)
    );
    assert!(unready_model.trace.is_empty());

    // Ready & free -> Ok(OK), zero IO.
    let (mut gated, mut transport) = EventModel::gated();
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut gated, surface),
        Ok(NvStatus::OK)
    );
    assert!(gated.inner.trace.is_empty());

    // Time out a fixed-surface command on seq 1.
    let before = command_free(&transport);
    gated.inner.checks = vec![0x65];
    let mut rpc = volt_rail_status_rpc();
    assert_eq!(
        transport.execute_with_scratch_for_fixed_surface(
            &mut gated,
            Queue::Low,
            &mut rpc,
            scratch,
            surface,
        ),
        Ok(TIMEOUT)
    );
    assert_eq!(transport.fixed_surface_owner(surface), Some(1));

    // Direct re-execution while held refuses without allocating or publishing.
    let head = gated.inner.registers[&LPQ_HEAD];
    let held_free = command_free(&transport);
    assert_eq!(
        transport.execute_with_scratch_for_fixed_surface(
            &mut gated,
            Queue::Low,
            &mut rpc,
            scratch,
            surface,
        ),
        Ok(STATE_IN_USE)
    );
    assert!(!transport.last_execute_published());
    assert_eq!(gated.inner.registers[&LPQ_HEAD], head);
    assert_eq!(command_free(&transport), held_free);
    assert_eq!(transport.fixed_surface_owner(surface), Some(1));

    // Bounded acquire with no pending IRQ: exactly one interrupt_pass, still held.
    let passes = gated.inner.passes;
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut gated, surface),
        Ok(STATE_IN_USE)
    );
    assert_eq!(gated.inner.passes, passes + 1);
    assert!(transport.is_fixed_surface_held(surface));

    // Bounded acquire seeing MAILBOX_MARKER: clears marker, owner stays held.
    gated.mailbox0 = pmu_irq_service::MAILBOX_MARKER;
    gated.irqstat = pmu_irq_service::BIT_MESSAGE;
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut gated, surface),
        Ok(STATE_IN_USE)
    );
    assert_eq!(gated.mailbox0, 0);
    assert!(transport.is_fixed_surface_held(surface));

    // Bounded acquire seeing pre-retire service failure: returns Err, owner stays held.
    inject_reply(&mut gated.inner, 1, 1);
    gated.irqstat = pmu_irq_service::BIT_MESSAGE;
    gated.fail_msgq_head = true;
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut gated, surface),
        Err(INVALID_STATE)
    );
    assert!(transport.is_fixed_surface_held(surface));
    assert_eq!(command_free(&transport), held_free);

    // Clear the injected BAR0 fault: one bounded pass retires seq 1 and frees the surface.
    gated.fail_msgq_head = false;
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut gated, surface),
        Ok(NvStatus::OK)
    );
    assert!(!transport.is_fixed_surface_held(surface));
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(command_free(&transport), before);

    // Mixed BIT_MESSAGE | BIT_HALT on late reply: retires owner (consumed from MSGQ),
    // returns Err(NOT_SUPPORTED) so this call does not stage, and keeps !has_failed.
    gated.inner.checks = vec![0x65];
    assert_eq!(
        transport.execute_with_scratch_for_fixed_surface(
            &mut gated,
            Queue::Low,
            &mut rpc,
            scratch,
            surface,
        ),
        Ok(TIMEOUT)
    );
    assert_eq!(transport.fixed_surface_owner(surface), Some(2));
    inject_reply(&mut gated.inner, 2, 2);
    gated.irqstat = pmu_irq_service::BIT_MESSAGE | pmu_irq_service::BIT_HALT;
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut gated, surface),
        Err(NOT_SUPPORTED)
    );
    assert_eq!(gated.halted_calls, 1);
    assert!(!transport.has_failed());
    assert!(!transport.is_fixed_surface_held(surface));
    assert_eq!(command_free(&transport), before);

    // Failed transport refuses acquire immediately with Err(INVALID_STATE).
    transport.mark_failed();
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut gated, surface),
        Err(INVALID_STATE)
    );
}

/// Disjoint RPCs keep running while the fixed surface is held; a disjoint wait
/// retiring the owner releases it; wrapping all 64 sequence IDs and cancelling
/// an unrelated RPC on the old sequence ID never aliases ownership; and
/// retiring a foreign cancelled sequence never clears a newer fixed-surface owner.
#[test]
fn fixed_surface_survives_disjoint_rpcs_and_64_sequence_wrap() {
    let surface = FixedSurface::VoltRailStatus;
    let scratch = crate::gpu::pmu_volt::VOLT_RAIL_STATUS_ENTRY_BYTES;
    let (mut model, mut transport) = ready();
    let before = command_free(&transport);

    // 1) Fixed-surface command times out on seq 1.
    model.checks = vec![0x65];
    let mut status_rpc = volt_rail_status_rpc();
    assert_eq!(
        transport.execute_with_scratch_for_fixed_surface(
            &mut model,
            Queue::Low,
            &mut status_rpc,
            scratch,
            surface,
        ),
        Ok(TIMEOUT)
    );
    assert_eq!(transport.fixed_surface_owner(surface), Some(1));

    // 2) Disjoint inline RPC runs and succeeds on seq 2 while seq 1 holds fixed surface.
    model.passes = 0;
    model.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
    let mut inline_rpc = hshub_update();
    assert_eq!(
        transport.execute(&mut model, &mut inline_rpc),
        Ok(NvStatus::OK)
    );
    assert_eq!(transport.fixed_surface_owner(surface), Some(1));

    // 3) Next disjoint RPC's wait receives late reply for seq 1, clearing ownership.
    model.passes = 0;
    model.reply_sequence = Some(1);
    model.replies = vec![(1, 2, 2, 0, 0, 0, 4), (2, 3, 3, 0, 0, 0, 4)];
    assert_eq!(
        transport.execute(&mut model, &mut inline_rpc),
        Ok(NvStatus::OK)
    );
    assert!(!transport.is_fixed_surface_held(surface));
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(command_free(&transport), before);

    // 4) Run 61 more healthy inline RPCs (seqs 4..=63, 0 -> wraps next seq to 1).
    let mut msg_num = 4u16;
    for expected_seq in (4..SEQUENCES).chain([0]) {
        let tail = model.registers[&MSGQ_TAIL];
        model.passes = 0;
        model.replies = vec![(1, tail, msg_num, 0, 0, 0, 4)];
        msg_num += 1;
        assert_eq!(
            transport.execute(&mut model, &mut inline_rpc),
            Ok(NvStatus::OK)
        );
        let posted_idx = (model.registers[&LPQ_HEAD] + ELEMENTS - 1) % ELEMENTS;
        assert_eq!(model.element(posted_idx)[0xb], expected_seq);
    }

    // 5) Unrelated inline RPC times out on wrapped seq 1 (same seq/slot/heap as old owner!).
    model.passes = 0;
    model.replies.clear();
    model.checks = vec![0x65];
    assert_eq!(transport.execute(&mut model, &mut inline_rpc), Ok(TIMEOUT));
    assert_eq!(transport.cancelled_mask, 2);
    assert!(!transport.is_fixed_surface_held(surface));

    // 6) Fixed-surface acquire succeeds with zero IO and publishes on seq 2, then times out.
    model.trace.clear();
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut model, surface),
        Ok(NvStatus::OK)
    );
    assert!(model.trace.is_empty());
    model.checks = vec![0x65];
    assert_eq!(
        transport.execute_with_scratch_for_fixed_surface(
            &mut model,
            Queue::Low,
            &mut status_rpc,
            scratch,
            surface,
        ),
        Ok(TIMEOUT)
    );
    assert_eq!(transport.cancelled_mask, 0b110);
    assert_eq!(transport.fixed_surface_owner(surface), Some(2));

    // 7) Retiring foreign cancelled seq 1 must NOT clear fixed-surface owner seq 2.
    inject_reply(&mut model, 1, msg_num);
    msg_num += 1;
    let tail_before = model.registers[&MSGQ_TAIL];
    model.passes = 0;
    model.replies = vec![];
    // Deliver through receive (same take_cancelled path) and verify owner stays seq 2.
    let mut scratch_buf = [0xaau8; 0x18];
    assert_eq!(transport.receive(&mut model, &mut scratch_buf), Ok(()));
    assert_eq!(model.registers[&MSGQ_TAIL], (tail_before + 1) % ELEMENTS);
    assert_eq!(transport.cancelled_mask, 0b100);
    assert_eq!(transport.fixed_surface_owner(surface), Some(2));
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut model, surface),
        Ok(STATE_IN_USE)
    );

    // 8) Retiring seq 2 frees fixed-surface ownership.
    inject_reply(&mut model, 2, msg_num);
    assert_eq!(transport.receive(&mut model, &mut scratch_buf), Ok(()));
    assert_eq!(transport.cancelled_mask, 0);
    assert!(!transport.is_fixed_surface_held(surface));
    assert_eq!(command_free(&transport), before);
}

/// `shut_down` clears fixed-surface ownership so a fresh session reusing the
/// `Transport` via `receive_init` is never wedged by a pre-reset cancellation.
#[test]
fn fixed_surface_owner_clears_on_shut_down_and_reinit() {
    let surface = FixedSurface::VoltRailStatus;
    let scratch = crate::gpu::pmu_volt::VOLT_RAIL_STATUS_ENTRY_BYTES;
    let (mut model, mut transport) = ready();
    model.checks = vec![0x65];
    let mut rpc = volt_rail_status_rpc();
    assert_eq!(
        transport.execute_with_scratch_for_fixed_surface(
            &mut model,
            Queue::Low,
            &mut rpc,
            scratch,
            surface,
        ),
        Ok(TIMEOUT)
    );
    assert!(transport.is_fixed_surface_held(surface));

    transport.shut_down();
    assert!(!transport.is_fixed_surface_held(surface));
    assert_eq!(transport.cancelled_mask, 0);
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut model, surface),
        Ok(NOT_READY)
    );

    let mut fresh = Model::new(0);
    fresh.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
        .copy_from_slice(&init_message(&BTreeMap::new()));
    assert_eq!(transport.receive_init(&mut fresh), Ok(NvStatus::OK));
    fresh.registers.insert(MSGQ_HEAD, 1);
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut fresh, surface),
        Ok(NvStatus::OK)
    );
    fresh.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
    assert_eq!(
        transport.execute_with_scratch_for_fixed_surface(
            &mut fresh,
            Queue::Low,
            &mut rpc,
            scratch,
            surface,
        ),
        Ok(NvStatus::OK)
    );
    assert!(!transport.is_fixed_surface_held(surface));
}

/// Truncated replies (copied size or declared length below 22 bytes) after an
/// event carrying the owner's sequence at +0x14 must never release
/// `FixedSurface::VoltRailStatus` ownership, neither for an active wait nor
/// when two requests (LPQ VOLT_RAIL status + HPQ inline) are cancelled.
#[test]
fn truncated_reply_preserves_fixed_surface_ownership_until_valid_retirement() {
    let surface = FixedSurface::VoltRailStatus;
    let scratch = crate::gpu::pmu_volt::VOLT_RAIL_STATUS_ENTRY_BYTES;

    // 1) Cancelled two-request discrimination through gated IRQ service:
    //    LPQ VOLT_RAIL_GET_STATUS seq 1 + HPQ inline seq 2.
    for &(size, length) in &[
        (16u8, 12u16),
        (20, 16),
        (21, 17),
        (24, 12),
        (24, 16),
        (24, 17),
    ] {
        let (mut gated, mut transport) = EventModel::gated();
        gated.inner.registers.insert(HPQ_HEAD, 0);
        let before = command_free(&transport);

        gated.inner.checks = vec![0x65];
        let mut status_rpc = volt_rail_status_rpc();
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut gated,
                Queue::Low,
                &mut status_rpc,
                scratch,
                surface,
            ),
            Ok(TIMEOUT)
        );
        assert!(transport.is_fixed_surface_held(surface));

        gated.inner.checks = vec![0x65];
        let mut hpq_rpc = hshub_update();
        assert_eq!(
            transport.execute_on(&mut gated, Queue::High, &mut hpq_rpc),
            Ok(TIMEOUT)
        );
        assert!(transport.cancelled_offset(1).is_some());
        assert!(transport.cancelled_offset(2).is_some());

        // Seed self.message[20] = 1 with a 24-byte non-reply event, then
        // deliver a truncated reply for seq 2.
        enqueue_raw(
            &mut gated.inner,
            &message_element(0x0f, 24, 20, 0x0f, 5, 1, 0, 1, 0),
        );
        enqueue_raw(
            &mut gated.inner,
            &message_element(0x0f, size, length, 0x0f, 4, 2, 0, 2, 0),
        );
        gated.irqstat = pmu_irq_service::BIT_MESSAGE;
        assert_eq!(
            transport.try_acquire_fixed_surface(&mut gated, surface),
            Err(NOT_SUPPORTED),
            "size={size} length={length}"
        );
        assert!(transport.is_fixed_surface_held(surface));
        assert!(transport.cancelled_offset(1).is_some());
        assert!(transport.cancelled_offset(2).is_some());

        // Valid 24-byte reply for foreign seq 2 retires only seq 2; owner 1
        // stays held.
        enqueue_raw(
            &mut gated.inner,
            &message_element(0x0f, 24, 20, 0x0f, 4, 2, 0, 3, 0),
        );
        gated.irqstat = pmu_irq_service::BIT_MESSAGE;
        assert_eq!(
            transport.try_acquire_fixed_surface(&mut gated, surface),
            Ok(STATE_IN_USE)
        );
        assert!(transport.is_fixed_surface_held(surface));
        assert!(transport.cancelled_offset(1).is_some());
        assert!(transport.cancelled_offset(2).is_none());

        // Genuine 24-byte late reply for seq 1 retires owner 1 and releases the
        // fixed surface.
        enqueue_raw(
            &mut gated.inner,
            &message_element(0x0f, 24, 20, 0x0f, 4, 1, 0, 4, 0),
        );
        gated.irqstat = pmu_irq_service::BIT_MESSAGE;
        assert_eq!(
            transport.try_acquire_fixed_surface(&mut gated, surface),
            Ok(NvStatus::OK)
        );
        assert!(!transport.is_fixed_surface_held(surface));
        assert_eq!(transport.cancelled_mask, 0);
        assert_eq!(command_free(&transport), before);
    }

    // 2) Active VOLT_RAIL_GET_STATUS wait receiving an event with [20]=1
    //    followed by a truncated reply: wait fails with NOT_SUPPORTED,
    //    `cancel_published` retains VoltRailStatus ownership on seq 1, and only
    //    the subsequent valid 24-byte reply releases it.
    let (mut gated, mut transport) = EventModel::gated();
    let before = command_free(&transport);
    enqueue_raw(
        &mut gated.inner,
        &message_element(0x0f, 24, 20, 0x0f, 5, 1, 0, 1, 0),
    );
    enqueue_raw(
        &mut gated.inner,
        &message_element(0x0f, 20, 16, 0x0f, 4, 2, 0, 2, 0),
    );
    gated.irqstat = pmu_irq_service::BIT_MESSAGE;
    let mut rpc = volt_rail_status_rpc();
    let outcome = transport.execute_with_scratch_scoped(
        &mut gated,
        Queue::Low,
        &mut rpc,
        scratch,
        Some(surface),
    );
    assert_eq!(
        outcome,
        outcome_of(Err(NOT_SUPPORTED), true, ReplyCopy::None, false)
    );
    assert_eq!(
        classify_pmu_fan_load_reply(outcome, transport.has_failed()),
        PmuFanLoadReply::Uncertain(0x8000_0056)
    );
    assert!(transport.last_execute_published());
    assert!(transport.is_fixed_surface_held(surface));
    assert!(transport.cancelled_offset(1).is_some());

    // Without a valid reply, reacquire stays STATE_IN_USE.
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut gated, surface),
        Ok(STATE_IN_USE)
    );
    // Genuine 24-byte reply for seq 1 clears ownership and restores heap.
    enqueue_raw(
        &mut gated.inner,
        &message_element(0x0f, 24, 20, 0x0f, 4, 1, 0, 3, 0),
    );
    gated.irqstat = pmu_irq_service::BIT_MESSAGE;
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut gated, surface),
        Ok(NvStatus::OK)
    );
    assert!(!transport.is_fixed_surface_held(surface));
    assert_eq!(command_free(&transport), before);
}

fn fan_cooler_status_rpc() -> [u8; 0x14] {
    let mut rpc = [0u8; 0x14];
    (rpc[1], rpc[0x10], rpc[0x11]) = (0x12, 0x16, 1);
    rpc
}

#[test]
fn fixed_surface_all_four_variants_retire_independently_and_clear_on_shut_down() {
    use FixedSurface as Fs;
    const ALL: [Fs; 4] = [
        Fs::VoltRailStatus,
        Fs::FanCoolerStatus,
        Fs::ThermDeviceSet,
        Fs::ThermChannelSet,
    ];
    let (mut m, mut t) = ready();
    let run = |t: &mut Transport, m: &mut Model, s: Fs| {
        let mut rpc = fan_cooler_status_rpc();
        if s == Fs::VoltRailStatus {
            rpc = volt_rail_status_rpc();
        }
        t.execute_with_scratch_for_fixed_surface(m, Queue::Low, &mut rpc, 0x20, s)
    };
    let all_held = |t: &Transport, want: [bool; 4]| {
        ALL.iter()
            .zip(want)
            .all(|(&s, w)| t.is_fixed_surface_held(s) == w)
    };

    // 1. Hold all 4 surfaces simultaneously (seqs 1..=4); retry returns STATE_IN_USE unpublished.
    let mut held = [false; 4];
    for (i, &s) in ALL.iter().enumerate() {
        m.checks = vec![TIMEOUT.0];
        assert_eq!(run(&mut t, &mut m, s), Ok(TIMEOUT));
        held[i] = true;
        assert!(all_held(&t, held));
    }
    let lpq = m.registers[&LPQ_HEAD];
    assert_eq!(run(&mut t, &mut m, Fs::FanCoolerStatus), Ok(STATE_IN_USE));
    assert_eq!(m.registers[&LPQ_HEAD], lpq);
    assert!(!t.last_execute_published());

    // 2. Out-of-order late replies release only the matching owner (3=ThermDeviceSet first).
    for (step, seq) in [3u8, 1, 4, 2].into_iter().enumerate() {
        let slot = (step + 1) as u32;
        (m.passes, m.reply_sequence, m.replies) =
            (0, Some(seq), vec![(1, slot, slot as u16, 0, 0, 0, 4)]);
        let want = if step < 3 { STATE_IN_USE } else { NvStatus::OK };
        assert_eq!(
            t.try_acquire_fixed_surface(&mut m, Fs::FanCoolerStatus),
            Ok(want)
        );
        held[usize::from(seq - 1)] = false;
        assert!(t.cancelled_offset(seq).is_none() && all_held(&t, held));
    }

    // 3. shut_down clears ownership across every variant from the independent list.
    m.replies.clear();
    for &s in &ALL {
        m.checks = vec![TIMEOUT.0];
        assert_eq!(run(&mut t, &mut m, s), Ok(TIMEOUT));
        assert!(t.is_fixed_surface_held(s));
    }
    t.shut_down();
    assert!(!t.is_ready() && all_held(&t, [false; 4]));
    assert!(!t.has_lost_voltage_authority());
}

#[test]
fn therm_and_fan_group_sets_hold_their_own_area_until_a_clean_late_reply() {
    use FixedSurface as Fs;
    let groups = [
        (0x14, 0x22, Fs::ThermDeviceSet),
        (0x14, 0x23, Fs::ThermChannelSet),
        (0x12, 0x16, Fs::FanCoolerSet),
        (0x12, 0x17, Fs::FanPolicySet),
    ];
    assert_eq!(Fs::of_group_set(0x0e, 0x12), Some(Fs::VoltRailSet));
    for (unit, class) in [(0x0e, 0x11), (0x0e, 0x13), (0x12, 0x22), (0x14, 0x16)] {
        assert_eq!(Fs::of_group_set(unit, class), None);
    }
    for (unit, class, surface) in groups {
        assert_eq!(Fs::of_group_set(unit, class), Some(surface));
        let (mut m, mut t) = roomy_transport();
        let set = |m: &mut Model, t: &mut Transport| {
            let mut rpc = crate::gpu::pmu_volt::build_unit_boardobjgrp_rpc(unit, class, false);
            t.execute_with_scratch_outcome(m, Queue::Low, &mut rpc, 0x30, Some(surface))
        };
        m.checks = vec![TIMEOUT.0];
        let out = set(&mut m, &mut t);
        assert_eq!(out, outcome_of(Ok(TIMEOUT), true, ReplyCopy::None, false));
        let areas = Fs::RELEASE_BEFORE_RETIRE.into_iter();
        for area in areas.chain(Fs::RELEASE_AFTER_RETIRE) {
            assert_eq!(t.is_fixed_surface_held(area), area == surface);
        }
        // The area is refused before a second command is posted.
        let out = set(&mut m, &mut t);
        let refused = outcome_of(Ok(STATE_IN_USE), false, ReplyCopy::None, false);
        assert_eq!(out, refused);

        // A late reply with a wrong number is not an answer to this SET.
        inject_reply(&mut m, 1, 9);
        assert_eq!(t.receive(&mut m, &mut []), Err(INVALID_STATE));
        assert!(t.is_fixed_surface_held(surface) && t.sequence_in_use(1));
        inject_reply(&mut m, 1, 10);
        assert_eq!(t.receive(&mut m, &mut []), Ok(()));
        assert!(!t.is_fixed_surface_held(surface) && !t.sequence_in_use(1));
    }
}

#[test]
fn damaged_late_group_set_reply_during_another_wait_keeps_the_area() {
    use FixedSurface as Fs;
    // (number of the late reply, its checksum error, number of the waiter's reply, freed)
    let cases = [(7, 0, 8, false), (1, 1, 2, false), (1, 0, 2, true)];
    for (unit, class, surface) in [
        (0x14, 0x22, Fs::ThermDeviceSet),
        (0x12, 0x17, Fs::FanPolicySet),
    ] {
        for (late, bad, own, freed) in cases {
            let (mut m, mut t) = roomy_transport();
            let mut rpc = crate::gpu::pmu_volt::build_unit_boardobjgrp_rpc(unit, class, false);
            m.checks = vec![TIMEOUT.0];
            let out =
                t.execute_with_scratch_outcome(&mut m, Queue::Low, &mut rpc, 0x30, Some(surface));
            assert_eq!(out.status, Ok(TIMEOUT));
            assert!(t.is_fixed_surface_held(surface));

            // The late reply arrives while the next command waits for its own.
            (m.passes, m.reply_sequence) = (0, Some(1));
            m.replies = vec![(1, 1, late, 0, 0, bad, 4), (2, 2, own, 0, 0, 0, 4)];
            let mut next = hshub_update();
            let out = t.execute_outcome(&mut m, &mut next);
            assert_eq!(out.status, Ok(NvStatus::OK), "{surface:?} {late} {bad}");
            assert_eq!(out.irregular, !freed, "{surface:?} {late} {bad}");
            assert_eq!(
                t.is_fixed_surface_held(surface),
                !freed,
                "{surface:?} {late} {bad}"
            );
            assert_eq!(t.sequence_in_use(1), !freed, "{surface:?} {late} {bad}");
            // The end of the PMU session frees what never got a clean reply.
            t.shut_down();
            assert!(!t.is_fixed_surface_held(surface) && !t.sequence_in_use(1));
        }
    }
}

#[test]
fn late_retirement_error_preserves_only_the_rail_status_owner() {
    use FixedSurface as Fs;
    let (mut io, mut transport) = roomy_transport();
    let before = command_free(&transport);
    let surfaces = [
        Fs::VoltRailStatus,
        Fs::FanCoolerStatus,
        Fs::ThermDeviceSet,
        Fs::ThermChannelSet,
    ];
    for surface in surfaces {
        io.checks = vec![TIMEOUT.0];
        let mut rpc = if surface == Fs::VoltRailStatus {
            volt_rail_status_rpc()
        } else {
            fan_cooler_status_rpc()
        };
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut io,
                Queue::Low,
                &mut rpc,
                0x20,
                surface
            ),
            Ok(TIMEOUT)
        );
        assert!(transport.is_fixed_surface_held(surface));
    }
    io.fail_head_after_successful_copy = true;
    io.reply_copy_succeeded = true;
    for (index, surface) in surfaces.into_iter().enumerate() {
        let seq = index as u8 + 1;
        let keep = surface == Fs::VoltRailStatus;
        inject_reply(&mut io, seq, u16::from(seq));
        assert_eq!(transport.receive(&mut io, &mut []), Err(NvStatus(0x999)));
        assert_eq!(transport.cancelled_offset(seq), None);
        assert_eq!(transport.is_fixed_surface_held(surface), keep);
        assert_eq!(transport.sequence_in_use(seq), keep);
    }
    assert_eq!(command_free(&transport), before);
    io.fail_head_after_successful_copy = false;
    inject_reply(&mut io, 1, 5);
    assert_eq!(transport.receive(&mut io, &mut []), Err(NOT_SUPPORTED));
    assert_eq!(
        transport.try_acquire_fixed_surface(&mut io, Fs::VoltRailStatus),
        Ok(STATE_IN_USE)
    );
    transport.last_sequence = 63;
    assert_eq!(transport.next_sequence(), Some(0));
    transport.last_sequence = 0;
    assert_eq!(transport.next_sequence(), Some(2));
    transport.shut_down();
    assert!(!transport.is_fixed_surface_held(Fs::VoltRailStatus));
}

#[test]
fn execute_with_scratch_outcome_covers_sd28_and_error_paths() {
    use FixedSurface as Fs;
    use PmuFanLoadReply as Fan;
    use ReplyCopy as Copy;
    let (mut m, mut t) = ready();
    let unc = Fan::Uncertain(0x8000_0000);
    let chk = |out, exp, want, failed| {
        assert_eq!(out, exp);
        assert_eq!(classify_pmu_fan_load_reply(out, failed), want);
    };

    // 1. Unpublished refusal (raw FAN_LOAD blocked by SD-29) does not advance LPQ_HEAD.
    let lpq = m.registers[&LPQ_HEAD];
    let mut raw = build_pmu_fan_load_rpc(true);
    let out = t.execute_with_scratch_outcome(&mut m, Queue::Low, &mut raw, 0, None);
    let exp = outcome_of(Err(NOT_SUPPORTED), false, Copy::None, false);
    chk(out, exp, Fan::Rejected(NOT_SUPPORTED.0), t.has_failed());
    assert_eq!(m.registers[&LPQ_HEAD], lpq);

    // 2. PrivateShort, CallerFull (clean), and CallerFull + irregular checksum.
    let cases = [
        (1u32, 2u8, 1u8, 0u16, Copy::PrivateShort, false, unc),
        (2, 0, 0, 0, Copy::CallerFull, false, Fan::AckOk),
        (3, 0, 0, 1, Copy::CallerFull, true, unc),
    ];
    for (slot, fl, fw, bad, copy, irreg, want) in cases {
        (m.passes, m.replies) = (0, vec![(1, slot, slot as u16, fl, fw, bad, 4)]);
        let mut rpc = fan_cooler_status_rpc();
        let out = t.execute_with_scratch_outcome(&mut m, Queue::Low, &mut rpc, 0x70, None);
        chk(
            out,
            outcome_of(Ok(NvStatus::OK), true, copy, irreg),
            want,
            t.has_failed(),
        );
    }

    // 3. Published timeout -> ReplyCopy::None + Uncertain, holding ThermChannelSet until late reply.
    let (tc, td) = (Fs::ThermChannelSet, Fs::ThermDeviceSet);
    (m.passes, m.checks) = (0, vec![TIMEOUT.0]);
    m.replies.clear();
    let mut rpc = fan_cooler_status_rpc();
    let out = t.execute_with_scratch_outcome(&mut m, Queue::Low, &mut rpc, 0x70, Some(tc));
    let exp = outcome_of(Ok(TIMEOUT), true, Copy::None, false);
    chk(
        out,
        exp,
        Fan::Uncertain(0x8000_0000 | TIMEOUT.0),
        t.has_failed(),
    );
    assert_eq!(t.try_acquire_fixed_surface(&mut m, tc), Ok(STATE_IN_USE));
    (m.passes, m.reply_sequence, m.replies) = (0, Some(4), vec![(1, 4, 4, 0, 0, 0, 4)]);
    assert_eq!(t.try_acquire_fixed_surface(&mut m, tc), Ok(NvStatus::OK));
    assert!(!t.is_fixed_surface_held(tc));

    // 4. Post-publication wait error -> published = true, Uncertain, holding ThermDeviceSet.
    let mut broken = Broken(m);
    let mut rpc = fan_cooler_status_rpc();
    let out = t.execute_with_scratch_outcome(&mut broken, Queue::Low, &mut rpc, 0x70, Some(td));
    let exp = outcome_of(Err(NvStatus(0x999)), true, Copy::None, false);
    chk(out, exp, Fan::Uncertain(0x8000_0999), t.has_failed());
    assert!(t.is_fixed_surface_held(td));
}

#[test]
fn gv100_vf_status_post_uses_stock_scratch_and_checks_reply_framing() {
    use crate::gpu::pmu_clk_vf_status::{build_clk_vf_point_get_status_rpc, HEADER_BYTES};

    for checksum_error in [0, 1] {
        let (mut model, mut transport) = ready();
        let lpq = LPQ_OFFSET as usize;
        model.surface[lpq..lpq + COMMAND_ELEMENT as usize].fill(0xa5);
        let heap_before = command_free(&transport);
        model.inspect_lpq_post = Some(|element| {
            // Slot 0, reservation 0x138 (request 0x14 + scratch 0x110 + FBQ
            // overhead/alignment), heap offset 0x100, sequence 1.
            assert_eq!(
                hex(&element[..0x14]),
                "00000000380100010d0c01010000000014010000"
            );
            // Transport presets status at +4. Class 0x05, selector 0x01.
            assert_eq!(
                hex(&element[0x14..0x28]),
                "000d00001b000000000000000000000005010000"
            );
            assert!(element[0x28..].iter().all(|&byte| byte == 0));
        });
        model.replies = vec![(1, 1, 1, 0, 0, checksum_error, 4)];
        let mut request = build_clk_vf_point_get_status_rpc();
        let outcome = transport.execute_with_scratch_outcome(
            &mut model,
            Queue::Low,
            &mut request,
            HEADER_BYTES,
            None,
        );
        assert_eq!(
            outcome,
            outcome_of(
                Ok(NvStatus::OK),
                true,
                ReplyCopy::CallerFull,
                checksum_error != 0
            )
        );
        assert_eq!(outcome.has_clean_caller_reply(), checksum_error == 0);
        assert_eq!(
            request[0x10], 0x77,
            "the model's reply byte reached the caller"
        );
        assert_eq!(model.published_lpq, [(0x0d, 0, 5)]);
        assert_eq!(command_free(&transport), heap_before);
    }
}

fn refuse_post_ack_head(model: &mut Model, head: u32, reads: usize) {
    let lost = crate::gpu::stage::GPU_IS_LOST;
    model
        .read_overrides
        .extend(core::iter::repeat_n((MSGQ_HEAD, Ok(head)), reads));
    model.read_overrides.push_back((MSGQ_HEAD, Err(lost)));
}

#[test]
fn fan_group_status_reports_post_ack_receive_error() {
    let (mut model, mut transport) = ready();
    model.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
    refuse_post_ack_head(&mut model, 2, 3);
    let mut rpc = fan_cooler_status_rpc();
    let surface = Some(FixedSurface::FanCoolerStatus);
    let out =
        transport.execute_with_scratch_outcome(&mut model, Queue::Low, &mut rpc, 0x70, surface);
    let lost = crate::gpu::stage::GPU_IS_LOST;
    let expected = outcome_of(Err(lost), true, ReplyCopy::CallerFull, false);
    assert_eq!(out, expected);
    let reply = classify_pmu_fan_load_reply(out, transport.has_failed());
    assert_eq!(reply, PmuFanLoadReply::Uncertain(0x8000_0000 | lost.0));
}

#[test]
fn i2c_post_ack_error_prevents_copy_out() {
    use crate::gpu::{pmgr_i2c::I2cError, pmu_i2c::pmu_i2c_read_reg16_be};
    let (mut io, mut transport) = ready();
    io.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
    refuse_post_ack_head(&mut io, 2, 3);
    io.surface.resize(0x1_b900, 0xa5);
    let result = pmu_i2c_read_reg16_be(&mut io, &mut transport, 2, 0x40, 2, 100);
    assert_eq!(result, Err(I2cError::BusError));
}

#[test]
fn gv100_vf_output_copy_requires_clean_retirement() {
    use crate::gpu::pmu_clk_vf_status::{CLK_VF_POINT_STATUS_OFFSET, RM_WINDOW_BYTES};

    let start = CLK_VF_POINT_STATUS_OFFSET;
    let end = start + RM_WINDOW_BYTES;
    let output_read = format!("l:{:x}+{RM_WINDOW_BYTES:x}", SURFACE + start as u64);
    for (flags, status, checksum_error, fail_retire, expected) in [
        (0, 0, 0, false, Ok(())),
        (2, 0, 0, false, Err(INVALID_STATE)),
        (0, 0x13, 0, false, Err(TIMEOUT)),
        (0, 0, 1, false, Err(INVALID_STATE)),
        (0, 0, 0, true, Err(NvStatus(0x999))),
        (0, 0, 0, false, Err(crate::gpu::stage::GPU_IS_LOST)),
    ] {
        let (mut model, mut transport) = ready();
        model.surface.resize(end, 0xa5);
        model.surface[start] = 0x12;
        model.surface[end - 1] = 0x34;
        model.replies = vec![(1, 1, 1, flags, status, checksum_error, 4)];
        model.fail_head_after_successful_copy = fail_retire;
        if expected == Err(crate::gpu::stage::GPU_IS_LOST) {
            refuse_post_ack_head(&mut model, 2, 3);
        }

        let mut bytes = vec![0; RM_WINDOW_BYTES];
        let out = bytes.first_chunk_mut::<RM_WINDOW_BYTES>().unwrap();
        assert_eq!(transport.read_gv100_vf_status(&mut model, out), expected);
        assert_eq!(
            transport.is_fixed_surface_held(FixedSurface::ClkVfPointStatus),
            fail_retire || checksum_error != 0
        );
        if expected.is_ok() {
            assert_eq!(out, &model.surface[start..end]);
            let retire = model
                .trace
                .iter()
                .rposition(|entry| entry == "r:10a804:1")
                .unwrap();
            assert!(retire < model.trace.len() - 1);
            assert_eq!(model.trace.last(), Some(&output_read));
        } else {
            assert!(out.iter().all(|&byte| byte == 0));
            assert!(!model.trace.contains(&output_read));
        }
    }
}

#[test]
fn seq_script_holds_surface_on_retire_error_and_irregular_reply() {
    for (checksum_error, fail_retire, expected) in [
        (0, false, Ok(NvStatus::OK)),
        (1, false, Err(INVALID_STATE)),
        (0, true, Err(NvStatus(0x999))),
    ] {
        let (mut model, mut transport) = ready();
        model.replies = vec![(1, 1, 1, 0, 0, checksum_error, 4)];
        model.fail_head_after_successful_copy = fail_retire;
        let mut rpc = [0u8; 0x20];
        rpc[1] = 0x02;
        let out = transport.execute_with_scratch_outcome(
            &mut model,
            Queue::Low,
            &mut rpc,
            0,
            Some(FixedSurface::SeqScript),
        );
        assert_eq!(out.status, expected);
        assert_eq!(
            transport.is_fixed_surface_held(FixedSurface::SeqScript),
            fail_retire || checksum_error != 0
        );
    }
}

#[test]
fn gv100_vf_output_timeout_waits_for_clean_matching_late_retirement() {
    use crate::gpu::pmu_clk_vf_status::{CLK_VF_POINT_STATUS_OFFSET, RM_WINDOW_BYTES};

    let (mut model, mut transport) = ready();
    let surface = FixedSurface::ClkVfPointStatus;
    let mut bytes = vec![0; RM_WINDOW_BYTES];
    let out = bytes.first_chunk_mut::<RM_WINDOW_BYTES>().unwrap();
    let heap_before = command_free(&transport);
    model.checks = vec![0x65];
    assert_eq!(
        transport.read_gv100_vf_status(&mut model, out),
        Err(TIMEOUT)
    );
    assert_eq!(transport.fixed_surface_owner(surface), Some(1));
    assert!(transport.cancelled_offset(1).is_some());

    let status_count = model.published_lpq.len();
    assert_eq!(
        transport.read_gv100_vf_status(&mut model, out),
        Err(STATE_IN_USE)
    );
    assert_eq!(model.published_lpq.len(), status_count);
    for (sequence, skipped, checksum_error, result) in [
        (2, 0, 0, Err(NOT_SUPPORTED)),
        (1, 0, 1, Err(INVALID_STATE)),
        (1, 1, 0, Err(INVALID_STATE)),
        (1, 0, 0, Ok(())),
    ] {
        let number = transport.next_number + skipped;
        enqueue_raw(
            &mut model,
            &reply_message(sequence, (0, 0, number, 0, 0, checksum_error, 4)),
        );
        assert_eq!(
            transport.receive(&mut model, &mut []),
            result,
            "sequence {sequence}, {skipped} numbers skipped, checksum error {checksum_error}"
        );
        assert_eq!(transport.is_fixed_surface_held(surface), result.is_err());
        assert_eq!(transport.cancelled_offset(1).is_some(), result.is_err());
    }
    assert_eq!(command_free(&transport), heap_before);

    // A clean late reply whose retirement fails ends the cancelled sequence,
    // but the window stays held until teardown (SD-107), also when the reply
    // is repeated.
    model.checks = vec![0x65];
    assert_eq!(
        transport.read_gv100_vf_status(&mut model, out),
        Err(TIMEOUT)
    );
    assert_eq!(transport.fixed_surface_owner(surface), Some(2));
    model.fail_head_after_successful_copy = true;
    model.reply_copy_succeeded = true;
    for result in [Err(NvStatus(0x999)), Err(NOT_SUPPORTED)] {
        inject_reply(&mut model, 2, transport.next_number);
        assert_eq!(transport.receive(&mut model, &mut []), result);
        assert_eq!(
            transport.fixed_surface_owner(surface),
            Some(2),
            "VF owner after a late reply that returned {result:?}"
        );
        assert_eq!(transport.cancelled_offset(2), None);
    }
    let status_count = model.published_lpq.len();
    assert_eq!(
        transport.read_gv100_vf_status(&mut model, out),
        Err(STATE_IN_USE)
    );
    assert_eq!(model.published_lpq.len(), status_count);
    transport.shut_down();
    assert!(!transport.is_fixed_surface_held(surface));
    assert!(out.iter().all(|&byte| byte == 0));

    let output_read = format!(
        "l:{:x}+{RM_WINDOW_BYTES:x}",
        SURFACE + CLK_VF_POINT_STATUS_OFFSET as u64
    );
    assert!(!model.trace.contains(&output_read));
}

fn outcome_of(
    status: Result<NvStatus, NvStatus>,
    published: bool,
    reply_copy: ReplyCopy,
    irregular: bool,
) -> ExecuteOutcome {
    ExecuteOutcome {
        status,
        published,
        reply_copy,
        irregular,
    }
}

fn run_checked<S: Io>(
    transport: &mut Transport,
    io: &mut S,
    req: &mut [u8],
) -> (ExecuteOutcome, PmuFanLoadReply) {
    let out = transport.execute_with_scratch_scoped(io, Queue::Low, req, 0, None);
    (
        out,
        classify_pmu_fan_load_reply(out, transport.has_failed()),
    )
}

#[track_caller]
fn check_reply(
    transport: &mut Transport,
    model: &mut Model,
    req: &mut [u8],
    replies: Vec<Reply>,
    exp_out: ExecuteOutcome,
    exp_reply: PmuFanLoadReply,
) {
    model.passes = 0;
    model.replies = replies;
    assert_eq!(run_checked(transport, model, req), (exp_out, exp_reply));
}

fn full_wait_transport(wait_queue: bool) -> (Model, Transport) {
    if wait_queue {
        let (mut m, mut t) = roomy_transport();
        leave_unanswered(&mut m, &mut t, Queue::Low, ELEMENTS - 1);
        (m, t)
    } else {
        let (mut m, mut t) = ready();
        let before = command_free(&t);
        leave_unanswered(&mut m, &mut t, Queue::Low, before / 0x40);
        (m, t)
    }
}

#[test]
fn classify_pmu_fan_load_reply_matrix() {
    assert!(!ReplyCopy::None.is_caller_full() && !ReplyCopy::PrivateShort.is_caller_full());
    assert!(ReplyCopy::CallerFull.is_caller_full());
    assert_eq!(
        (firmware_status(0x04), firmware_status(0x13)),
        (TIMEOUT, TIMEOUT)
    );
    let statuses = [
        Ok(NvStatus::OK),
        Ok(TIMEOUT),
        Ok(firmware_status(0x04)),
        Ok(firmware_status(0x13)),
        Ok(NOT_SUPPORTED),
        Ok(NOT_READY),
        Ok(GENERIC),
        Err(INVALID_STATE),
        Err(NOT_SUPPORTED),
    ];
    let mut counts = (0u32, 0u32, 0u32);
    for status in statuses {
        let code = match status {
            Ok(st) | Err(st) => st.0,
        };
        for published in [false, true] {
            for failed in [false, true] {
                for copy in [
                    ReplyCopy::None,
                    ReplyCopy::PrivateShort,
                    ReplyCopy::CallerFull,
                ] {
                    for irregular in [false, true] {
                        let outcome = outcome_of(status, published, copy, irregular);
                        let clean = !failed && copy == ReplyCopy::CallerFull && !irregular;
                        let expected = if !published {
                            PmuFanLoadReply::Rejected(code)
                        } else if status == Ok(NvStatus::OK) && clean {
                            PmuFanLoadReply::AckOk
                        } else if status.is_ok() && status != Ok(TIMEOUT) && clean {
                            PmuFanLoadReply::Rejected(code)
                        } else {
                            PmuFanLoadReply::Uncertain(0x8000_0000 | code)
                        };
                        let actual = classify_pmu_fan_load_reply(outcome, failed);
                        assert_eq!(actual, expected, "{outcome:?} failed={failed}");
                        match actual {
                            PmuFanLoadReply::AckOk => counts.0 += 1,
                            PmuFanLoadReply::Rejected(_) => counts.1 += 1,
                            PmuFanLoadReply::Uncertain(_) => counts.2 += 1,
                        }
                    }
                }
            }
        }
    }
    // 9 * 24 = 216: 1 AckOk, 108 unpublished + 3 clean rejections = 111, 104 Uncertain.
    assert_eq!(counts, (1, 111, 104));
}

/// Sweeps 256 firmware statuses across both 20-byte direction payloads (`+0x10`
/// = `1`/`0`) and both copy modes (`flags = 0` full with alternating byte-4
/// `STATUS_PRESET` vs `flags = 2` private short) via default `Io`, plus 16-byte
/// and HPQ command-slot trace controls.
#[test]
fn execute_outcome_all_256_statuses_both_directions_full_vs_short() {
    let (mut model, mut transport) = ready();
    let mut msg_num = 1u16;
    for dir in [true, false] {
        for fw in 0u8..=u8::MAX {
            let mapped = match firmware_status(fw) {
                NvStatus(0x2a) => NOT_SUPPORTED,
                st => st,
            };
            let full_reply = if mapped == NvStatus::OK {
                PmuFanLoadReply::AckOk
            } else if mapped == TIMEOUT {
                PmuFanLoadReply::Uncertain(0x8000_0000 | mapped.0)
            } else {
                PmuFanLoadReply::Rejected(mapped.0)
            };
            let cases = [
                (
                    0u8,
                    if fw & 1 == 0 { 0 } else { STATUS_PRESET },
                    mapped,
                    ReplyCopy::CallerFull,
                    full_reply,
                    fw,
                ),
                (
                    2,
                    0,
                    NvStatus::OK,
                    ReplyCopy::PrivateShort,
                    PmuFanLoadReply::Uncertain(0x8000_0000),
                    0,
                ),
            ];
            for (flags, b4, st, copy, reply, exp_b5) in cases {
                let mut req = [0u8; 0x14];
                (req[1], req[2], req[0x10]) = (UNIT_INIT, 0x09, u8::from(dir));
                let tail = model.registers[&MSGQ_TAIL];
                model.reply_byte4 = b4;
                check_reply(
                    &mut transport,
                    &mut model,
                    &mut req,
                    vec![(1, tail, msg_num, flags, fw, 0, 4)],
                    outcome_of(Ok(st), true, copy, false),
                    reply,
                );
                assert_eq!(req[5], exp_b5);
                msg_num = msg_num.wrapping_add(1);
            }
        }
    }
    assert_eq!(transport.irregular_messages, 0);

    // 16-byte caller buffer (same length as private scratch) and HPQ read-size trace controls.
    for (flags, copy, st) in [
        (0u8, ReplyCopy::CallerFull, NOT_SUPPORTED),
        (2, ReplyCopy::PrivateShort, NvStatus::OK),
    ] {
        let mut req16 = [0u8; 0x10];
        (req16[1], req16[2]) = (UNIT_INIT, 0x09);
        let tail = model.registers[&MSGQ_TAIL];
        model.passes = 0;
        model.replies = vec![(1, tail, msg_num, flags, 1, 0, 4)];
        msg_num = msg_num.wrapping_add(1);
        assert_eq!(
            run_checked(&mut transport, &mut model, &mut req16).0,
            outcome_of(Ok(st), true, copy, false)
        );
    }

    let (mut hpq_io, mut hpq_t) = EventModel::gated();
    hpq_io.inner.registers.insert(HPQ_HEAD, 0);
    for (idx, (flags, copy, read_len)) in [
        (0u8, ReplyCopy::CallerFull, 0x20usize),
        (2, ReplyCopy::PrivateShort, 0x10),
    ]
    .into_iter()
    .enumerate()
    {
        hpq_io.inner.trace.clear();
        enqueue_raw(
            &mut hpq_io.inner,
            &message_element(
                0x0f,
                24,
                20,
                0x0f,
                4,
                (idx + 1) as u8,
                flags,
                (idx + 1) as u16,
                0,
            ),
        );
        hpq_io.irqstat = pmu_irq_service::BIT_MESSAGE;
        assert_eq!(
            hpq_t.execute_with_scratch_scoped(
                &mut hpq_io,
                Queue::High,
                &mut hshub_update(),
                0,
                None
            ),
            outcome_of(Ok(NvStatus::OK), true, copy, false)
        );
        let tok = format!(
            "l:{:x}+{:x}",
            SURFACE + u64::from(HPQ_OFFSET + (idx as u32) * COMMAND_ELEMENT + REQUEST_OFFSET),
            read_len
        );
        assert!(
            hpq_io.inner.trace.contains(&tok),
            "{:?}",
            hpq_io.inner.trace
        );
    }
}

/// Whole-call irregular and queue-rejected framing controls: bad
/// checksum/number, irregular rejection, interleaved event, gated trailing
/// rejected frames (clean, all three checksum-valid rejected forms, corrupt,
/// and saturated `u32::MAX` with clean follow-up), saturated `u32::MAX` across
/// post-doorbell and pre-publication heap/queue waits, standalone `receive`
/// isolation, and preserved generic `Transport::execute` status.
#[test]
fn execute_outcome_irregular_and_saturated_pre_wait_controls() {
    let ok_full = outcome_of(Ok(NvStatus::OK), true, ReplyCopy::CallerFull, false);
    let ok_irreg = outcome_of(Ok(NvStatus::OK), true, ReplyCopy::CallerFull, true);
    let unc_ok = PmuFanLoadReply::Uncertain(0x8000_0000);

    for (num, fw, bad, next_num, st) in [
        (1u16, 0u8, 1u16, 2u16, NvStatus::OK),
        (9, 0, 0, 10, NvStatus::OK),
        (1, 1, 1, 2, NOT_SUPPORTED),
    ] {
        let (mut model, mut transport) = ready();
        check_reply(
            &mut transport,
            &mut model,
            &mut hshub_update(),
            vec![(1, 1, num, 0, fw, bad, 4)],
            outcome_of(Ok(st), true, ReplyCopy::CallerFull, true),
            PmuFanLoadReply::Uncertain(0x8000_0000 | st.0),
        );
        assert_eq!(transport.irregular_messages, 1);
        check_reply(
            &mut transport,
            &mut model,
            &mut hshub_update(),
            vec![(1, 2, next_num, 0, 0, 0, 4)],
            ok_full,
            PmuFanLoadReply::AckOk,
        );
    }

    // Interleaved irregular event before clean matched reply -> Uncertain.
    let (mut gated, mut transport) = EventModel::gated();
    enqueue_raw(
        &mut gated.inner,
        &message_element(0x03, 24, 20, 0x03, 0, 0, 0, 9, 1),
    );
    enqueue_raw(
        &mut gated.inner,
        &message_element(0x0f, 24, 20, 0x0f, 4, 1, 0, 2, 0),
    );
    gated.irqstat = pmu_irq_service::BIT_MESSAGE;
    assert_eq!(
        run_checked(&mut transport, &mut gated, &mut hshub_update()),
        (ok_irreg, unc_ok)
    );
    assert_eq!(transport.irregular_messages, 1);

    // Gated trailing MSGQ frame after clean matched reply: clean control vs
    // checksum-valid rejected forms (`size > 0x30`, `unit >= 0x22`,
    // `length + 4 >= 0x40`), corrupt rejected form, and saturated
    // `rejected_messages = u32::MAX` (raw copy/status/counters stay separate;
    // clearing the stuck slot lets a clean follow-up classify `AckOk`).
    let msg_irq = pmu_irq_service::BIT_MESSAGE;
    let ack_ok = PmuFanLoadReply::AckOk;
    let gated_with_trailing = |trailing: [u8; MESSAGE_ELEMENT as usize]| {
        let (mut gated, transport) = EventModel::gated();
        enqueue_raw(
            &mut gated.inner,
            &message_element(0x0f, 24, 20, 0x0f, 4, 1, 0, 1, 0),
        );
        enqueue_raw(&mut gated.inner, &trailing);
        gated.irqstat = msg_irq;
        (gated, transport)
    };
    for (unit, size, len, bad, init_rej, out, reply, exp_rej, exp_irreg, tail, irq) in [
        (
            3u8, 24u8, 20u16, 0u16, 0u32, ok_full, ack_ok, 0u32, 0u32, 3u32, 0u32,
        ),
        (3, 49, 20, 0, 0, ok_irreg, unc_ok, 1, 0, 2, msg_irq),
        (0x22, 24, 20, 0, 0, ok_irreg, unc_ok, 1, 0, 2, msg_irq),
        (3, 24, 60, 0, 0, ok_irreg, unc_ok, 1, 0, 2, msg_irq),
        (3, 49, 20, 1, 0, ok_irreg, unc_ok, 1, 1, 2, msg_irq),
        (
            3,
            49,
            20,
            0,
            u32::MAX,
            ok_irreg,
            unc_ok,
            u32::MAX,
            0,
            2,
            msg_irq,
        ),
    ] {
        let (mut gated, mut transport) = gated_with_trailing(message_element(
            unit,
            size,
            len,
            3,
            0,
            0,
            0,
            if bad == 0 { 2 } else { 9 },
            bad,
        ));
        transport.rejected_messages = init_rej;
        assert_eq!(
            run_checked(&mut transport, &mut gated, &mut hshub_update()),
            (out, reply)
        );
        assert_eq!(
            (
                transport.rejected_messages,
                transport.irregular_messages,
                gated.inner.registers[&MSGQ_TAIL],
                gated.inner.registers[&MSGQ_HEAD],
                gated.irqstat,
            ),
            (exp_rej, exp_irreg, tail, 3, irq)
        );
        if bad != 0 {
            assert_eq!(transport.receive(&mut gated, &mut []), Ok(()));
            assert_eq!(
                (gated.inner.registers[&MSGQ_TAIL], transport.next_number),
                (tail, 2)
            );
            gated.inner.registers.insert(MSGQ_HEAD, tail);
            enqueue_raw(
                &mut gated.inner,
                &message_element(0x03, 24, 20, 0x03, 0, 0, 0, 2, 0),
            );
            assert_eq!(transport.receive(&mut gated, &mut []), Ok(()));
        } else {
            gated.inner.registers.insert(MSGQ_TAIL, 3);
        }
        enqueue_raw(
            &mut gated.inner,
            &message_element(0x0f, 24, 20, 0x0f, 4, 2, 0, 3, 0),
        );
        gated.irqstat = msg_irq;
        assert_eq!(
            run_checked(&mut transport, &mut gated, &mut hshub_update()),
            (ok_full, PmuFanLoadReply::AckOk)
        );
    }

    // Saturated `u32::MAX`: clean -> irregular -> clean, plus standalone `receive` isolation.
    let (mut model, mut transport) = ready();
    transport.irregular_messages = u32::MAX;
    for (pos, num, bad, out, reply) in [
        (1u32, 1u16, 0u16, ok_full, PmuFanLoadReply::AckOk),
        (2, 2, 1, ok_irreg, unc_ok),
        (3, 3, 0, ok_full, PmuFanLoadReply::AckOk),
    ] {
        check_reply(
            &mut transport,
            &mut model,
            &mut hshub_update(),
            vec![(1, pos, num, 0, 0, bad, 4)],
            out,
            reply,
        );
        assert_eq!(transport.irregular_messages, u32::MAX);
    }
    let mut ev_io = EventModel::new(model);
    enqueue_raw(
        &mut ev_io.inner,
        &message_element(0x03, 24, 20, 0x03, 0, 0, 0, 4, 1),
    );
    enqueue_raw(
        &mut ev_io.inner,
        &message_element(0x03, 49, 20, 0x03, 0, 0, 0, 5, 0),
    );
    assert_eq!(transport.receive(&mut ev_io, &mut [0u8; 0x18]), Ok(()));
    assert_eq!(transport.rejected_messages, 1);
    ev_io.inner.registers.insert(MSGQ_TAIL, 6);
    ev_io.inner.passes = 0;
    ev_io.inner.replies = vec![(1, 6, 6, 0, 0, 0, 4)];
    assert_eq!(
        run_checked(&mut transport, &mut ev_io, &mut hshub_update()),
        (ok_full, PmuFanLoadReply::AckOk)
    );

    // Pre-publication `MEMORY_CHECK_LINE` and `QUEUE_CHECK_LINE` waits at `u32::MAX`.
    for wait_queue in [false, true] {
        let (mut model, mut transport) = full_wait_transport(wait_queue);
        transport.irregular_messages = u32::MAX;
        model.reply_sequence = Some(1);
        check_reply(
            &mut transport,
            &mut model,
            &mut hshub_update(),
            vec![(2, 1, 1, 0, 0, 1, 4), (3, 2, 2, 0, 0, 0, 4)],
            ok_irreg,
            unc_ok,
        );
        assert_eq!(transport.irregular_messages, u32::MAX);
        let next = if wait_queue {
            model.reply_sequence = Some(2);
            vec![(1, 3, 3, 0, 0, 0, 4), (2, 4, 4, 0, 0, 0, 4)]
        } else {
            vec![(1, 3, 3, 0, 0, 0, 4)]
        };
        check_reply(
            &mut transport,
            &mut model,
            &mut hshub_update(),
            next,
            ok_full,
            PmuFanLoadReply::AckOk,
        );
    }
    let (mut model, mut transport) = full_wait_transport(true);
    transport.irregular_messages = u32::MAX;
    model.reply_sequence = Some(2);
    model.checks = vec![0, 0x65];
    check_reply(
        &mut transport,
        &mut model,
        &mut hshub_update(),
        vec![(1, 1, 1, 0, 0, 1, 4)],
        outcome_of(Ok(TIMEOUT), false, ReplyCopy::None, true),
        PmuFanLoadReply::Rejected(TIMEOUT.0),
    );

    // Public `Transport::execute` preserves stock irregular and trailing-rejected policy (`Ok(OK)`).
    let (mut model, mut transport) = ready();
    model.replies = vec![(1, 1, 99, 0, 0, 1, 4)];
    assert_eq!(
        transport.execute(&mut model, &mut hshub_update()),
        Ok(NvStatus::OK)
    );
    assert_eq!(transport.irregular_messages, 1);
    let (mut gated, mut transport) =
        gated_with_trailing(message_element(0x03, 49, 20, 0x03, 0, 0, 0, 2, 0));
    assert_eq!(
        transport.execute(&mut gated, &mut hshub_update()),
        Ok(NvStatus::OK)
    );
    assert_eq!(
        (transport.rejected_messages, transport.irregular_messages),
        (1, 0)
    );
}

/// Non-sticky copy evidence, preserved public `execute` semantics, and
/// late/unrelated reply controls.
#[test]
fn execute_outcome_late_short_non_sticky_and_unrelated_controls() {
    let ok_full = outcome_of(Ok(NvStatus::OK), true, ReplyCopy::CallerFull, false);
    let ok_short = outcome_of(Ok(NvStatus::OK), true, ReplyCopy::PrivateShort, false);
    let unc_ok = PmuFanLoadReply::Uncertain(0x8000_0000);

    // Non-sticky copy evidence across sequential calls + preserved public `execute`.
    let (mut model, mut transport) = ready();
    check_reply(
        &mut transport,
        &mut model,
        &mut hshub_update(),
        vec![(1, 1, 1, 0, 0, 0, 4)],
        ok_full,
        PmuFanLoadReply::AckOk,
    );
    check_reply(
        &mut transport,
        &mut model,
        &mut hshub_update(),
        vec![(1, 2, 2, 2, 1, 0, 4)],
        ok_short,
        unc_ok,
    );
    assert_eq!(
        run_checked(&mut transport, &mut model, &mut [0u8; 8]),
        (
            outcome_of(
                Err(NvStatus::INVALID_ARGUMENT),
                false,
                ReplyCopy::None,
                false
            ),
            PmuFanLoadReply::Rejected(NvStatus::INVALID_ARGUMENT.0),
        )
    );
    assert_eq!(
        run_checked(
            &mut Transport::default(),
            &mut Model::new(0),
            &mut hshub_update()
        ),
        (
            outcome_of(Ok(NOT_READY), false, ReplyCopy::None, false),
            PmuFanLoadReply::Rejected(NOT_READY.0),
        )
    );
    let (mut pub_m, mut pub_t) = ready();
    pub_m.replies = vec![(1, 1, 1, 2, 1, 0, 4)];
    let mut pub_rpc = hshub_update();
    assert_eq!(pub_t.execute(&mut pub_m, &mut pub_rpc), Ok(NvStatus::OK));
    assert_eq!(pub_rpc[5], 0);
    pub_m.passes = 0;
    pub_m.replies = vec![(1, 2, 2, 0, 0x15, 0, 4)];
    assert_eq!(pub_t.execute(&mut pub_m, &mut pub_rpc), Ok(NOT_SUPPORTED));

    // Cancelled seq 1 late reply (`flags=0`) during seq 2 wait never forges `CallerFull`.
    for (r2, out, reply) in [
        (
            Some((2u32, 2u32, 2u16, 2u8, 0u8, 0u16, 4u8)),
            ok_short,
            unc_ok,
        ),
        (
            Some((2, 2, 2, 0, 1, 0, 4)),
            outcome_of(Ok(NOT_SUPPORTED), true, ReplyCopy::CallerFull, false),
            PmuFanLoadReply::Rejected(NOT_SUPPORTED.0),
        ),
        (
            None,
            outcome_of(Ok(TIMEOUT), true, ReplyCopy::None, false),
            PmuFanLoadReply::Uncertain(0x8000_0065),
        ),
    ] {
        let (mut model, mut transport, before) = timed_out_transport();
        model.reply_sequence = Some(1);
        let mut replies = vec![(1, 1, 1, 0, 0, 0, 4)];
        if let Some(second) = r2 {
            replies.push(second);
            model.checks.clear();
        } else {
            model.checks = vec![0, 0x65];
        }
        check_reply(
            &mut transport,
            &mut model,
            &mut hshub_update(),
            replies,
            out,
            reply,
        );
        assert_eq!(transport.cancelled_offset(1), None);
        if r2.is_some() {
            assert_eq!(
                (transport.cancelled_mask, command_free(&transport)),
                (0, before)
            );
        } else {
            assert!(transport.cancelled_offset(2).is_some());
        }
    }

    // Unrelated clean event before matched reply under gated IRQ service.
    for (flags, out, reply) in [
        (0u8, ok_full, PmuFanLoadReply::AckOk),
        (2, ok_short, unc_ok),
    ] {
        let (mut gated, mut transport) = EventModel::gated();
        enqueue_raw(
            &mut gated.inner,
            &message_element(0x03, 24, 20, 0x03, 0, 0, 0, 1, 0),
        );
        enqueue_raw(
            &mut gated.inner,
            &message_element(0x0f, 24, 20, 0x0f, 4, 1, flags, 2, 0),
        );
        gated.irqstat = pmu_irq_service::BIT_MESSAGE;
        assert_eq!(
            run_checked(&mut transport, &mut gated, &mut hshub_update()),
            (out, reply)
        );
    }
}

mod fan_session_tests {
    use super::*;
    use crate::gpu::fan_cooler::{
        verified_summary, Gv100CoolingSession, PmuFanIdentity, PmuFanIo, PmuFanOwnership,
        VbiosCoolingConfig, VbiosFanTableSummary,
    };

    const PASSIVE_SUMMARY: VbiosFanTableSummary = verified_summary(0, 0, 0, 0);
    const ACTIVE_SCI_SUMMARY: VbiosFanTableSummary = verified_summary(1, 1, 1, 1);
    const ACTIVE_SCI_SLOT1_SUMMARY: VbiosFanTableSummary = verified_summary(2, 1, 2, 2);
    const ACTIVE_NON_SCI_SUMMARY: VbiosFanTableSummary = verified_summary(1, 1, 1, 0);

    const FREE_UNCONFIRMED: (Option<PmuFanOwnership>, bool, bool, bool) =
        (Some(PmuFanOwnership::NotLoaded), false, false, false);
    const FREE_PASSIVE: (Option<PmuFanOwnership>, bool, bool, bool) =
        (Some(PmuFanOwnership::NotLoaded), false, false, true);
    const HELD_CONFIRMED: (Option<PmuFanOwnership>, bool, bool, bool) =
        (Some(PmuFanOwnership::Loaded), true, true, true);
    const HELD_UNCONFIRMED: (Option<PmuFanOwnership>, bool, bool, bool) =
        (Some(PmuFanOwnership::Loaded), true, true, false);
    const HELD_UNCERTAIN: (Option<PmuFanOwnership>, bool, bool, bool) =
        (Some(PmuFanOwnership::LoadUncertain), true, true, false);
    const UNBOUND_FAIL_CLOSED: (Option<PmuFanOwnership>, bool, bool, bool) =
        (None, true, true, false);

    impl PmuFanIo for Model {
        fn pmu_fan_identity(&self, transport: &Transport) -> Option<PmuFanIdentity> {
            let (expected, id) = self.fan_binding?;
            expected
                .is_none_or(|ptr| core::ptr::eq(transport, ptr))
                .then_some(id)
        }
    }

    impl PmuFanIo for EventModel {
        fn pmu_fan_identity(&self, transport: &Transport) -> Option<PmuFanIdentity> {
            self.inner.pmu_fan_identity(transport)
        }
    }

    impl PmuFanIo for FailDoorbell {
        fn pmu_fan_identity(&self, transport: &Transport) -> Option<PmuFanIdentity> {
            self.inner.pmu_fan_identity(transport)
        }
    }

    fn bound_ready(gpu_id: u32, generation: u64) -> (Model, std::boxed::Box<Transport>) {
        let (mut model, transport) = ready();
        model.registers.insert(HPQ_HEAD, 0);
        let transport = std::boxed::Box::new(transport);
        model.fan_binding = Some((Some(&*transport), PmuFanIdentity { gpu_id, generation }));
        (model, transport)
    }

    fn bound_model(transport: &Transport, gpu_id: u32, generation: u64) -> Model {
        let mut model = Model::new(0);
        model.registers.insert(HPQ_HEAD, 0);
        model.fan_binding = Some((Some(transport), PmuFanIdentity { gpu_id, generation }));
        model
    }

    fn schedule_reply(
        model: &mut Model,
        transport: &Transport,
        flags: u8,
        fw_status: u8,
        number_delta: u16,
        bad: u16,
    ) {
        let pass = model.passes + 1;
        let pos = model.registers[&MSGQ_TAIL];
        let number = transport.next_number.wrapping_add(number_delta);
        model
            .replies
            .push((pass, pos, number, flags, fw_status, bad, 4));
    }

    fn reinit_model(model: &mut Model, transport: &mut Transport) -> Result<NvStatus, NvStatus> {
        model.registers.insert(MSGQ_TAIL, 0);
        model.registers.insert(MSGQ_HEAD, 0);
        model.registers.insert(LPQ_HEAD, 0);
        model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
            .copy_from_slice(&init_message(&BTreeMap::new()));
        let res = transport.receive_init(model);
        if transport.is_ready() {
            model.registers.insert(MSGQ_HEAD, 1);
        }
        res
    }

    fn session_tuple(
        session: &Gv100CoolingSession,
        transport: &Transport,
        io: &impl PmuFanIo,
    ) -> (Option<PmuFanOwnership>, bool, bool, bool) {
        (
            session.ownership(transport, io),
            session.requires_unload(transport, io),
            session.bars_direct_override(transport, io),
            session.cooling_confirmed(transport, io),
        )
    }

    fn ack_load(session: &mut Gv100CoolingSession, transport: &mut Transport, model: &mut Model) {
        schedule_reply(model, transport, 0, 0, 0, 0);
        assert_eq!(
            session.load_pmu_fan(transport, model),
            PmuFanLoadReply::AckOk
        );
    }

    fn ack_unload(session: &mut Gv100CoolingSession, transport: &mut Transport, model: &mut Model) {
        schedule_reply(model, transport, 0, 0, 0, 0);
        assert_eq!(session.unload_pmu_fan(transport, model), Ok(()));
    }

    #[test]
    fn post_ack_errors_keep_fan_ownership_uncertain() {
        use crate::gpu::stage::GPU_IS_LOST;
        for load in [true, false] {
            for (mode, expected) in [(0, GPU_IS_LOST), (1, NOT_SUPPORTED), (2, GPU_IS_LOST)] {
                let (mut io, mut transport, mut session) =
                    new_configured_session(ACTIVE_SCI_SUMMARY);
                if !load {
                    ack_load(&mut session, &mut transport, &mut io);
                }
                schedule_reply(&mut io, &transport, 0, 0, 0, 0);
                let head = io.registers[&MSGQ_TAIL] + 1;
                if mode == 0 {
                    refuse_post_ack_head(&mut io, head, 3);
                } else {
                    io.trailing = 1;
                    let (unit, checksum) = if mode == 1 { (0, 0) } else { (0x0f, 1) };
                    let number = transport.next_number + 1;
                    let next = message_element(unit, 24, 20, unit, 4, 1, 0, number, checksum);
                    let start = (MSGQ_OFFSET + head * MESSAGE_ELEMENT) as usize;
                    io.surface[start..start + next.len()].copy_from_slice(&next);
                    if mode == 2 {
                        refuse_post_ack_head(&mut io, head + 1, 5);
                    }
                }
                let code = 0x8000_0000 | expected.0;
                if load {
                    assert_eq!(
                        session.load_pmu_fan(&mut transport, &mut io),
                        PmuFanLoadReply::Uncertain(code)
                    );
                } else {
                    assert_eq!(session.unload_pmu_fan(&mut transport, &mut io), Err(code));
                }
                assert_eq!(session_tuple(&session, &transport, &io), HELD_UNCERTAIN);
                assert_eq!(transport.irregular_messages, 0);
                assert_eq!(transport.cancelled_mask, 0);
                assert!(transport.pending.is_none());
            }
        }
    }

    fn rejected_load(
        session: &mut Gv100CoolingSession,
        transport: &mut Transport,
        model: &mut Model,
    ) {
        schedule_reply(model, transport, 0, 1, 0, 0);
        assert_eq!(
            session.load_pmu_fan(transport, model),
            PmuFanLoadReply::Rejected(NOT_SUPPORTED.0)
        );
    }

    fn new_configured_session(
        summary: VbiosFanTableSummary,
    ) -> (Model, std::boxed::Box<Transport>, Gv100CoolingSession) {
        let (model, mut transport) = bound_ready(1, 1);
        let mut session = Gv100CoolingSession::new(&mut transport, &model).unwrap();
        assert_eq!(session.set_vbios(&mut transport, &model, summary), Ok(()));
        (model, transport, session)
    }

    fn assert_unbound_and_rejected(
        handle: &mut Gv100CoolingSession,
        transport: &mut Transport,
        model: &mut Model,
    ) {
        let pub_before = model.published_lpq.len();
        let trace_before = model.trace.len();
        assert_eq!(handle.vbios(transport, model), VbiosCoolingConfig::Unknown);
        assert_eq!(session_tuple(handle, transport, model), UNBOUND_FAIL_CLOSED);
        assert_eq!(
            handle.set_vbios(transport, model, PASSIVE_SUMMARY),
            Err(INVALID_STATE.0)
        );
        assert_eq!(
            handle.load_pmu_fan(transport, model),
            PmuFanLoadReply::Rejected(INVALID_STATE.0)
        );
        assert_eq!(
            handle.unload_pmu_fan(transport, model),
            Err(INVALID_STATE.0)
        );
        assert_eq!(model.published_lpq.len(), pub_before);
        assert_eq!(model.trace.len(), trace_before);
    }

    fn dispatch_public_route<S: Io>(
        transport: &mut Transport,
        io: &mut S,
        route: usize,
        request: &mut [u8],
    ) -> Result<NvStatus, NvStatus> {
        match route {
            0 => transport.execute(io, request),
            1 => transport.execute_on(io, Queue::Low, request),
            2 => transport.execute_on(io, Queue::High, request),
            3 => transport.execute_with_scratch(io, Queue::Low, request, 0x40),
            4 => transport.execute_with_scratch(io, Queue::High, request, 0x40),
            5 => transport.execute_with_scratch_for_fixed_surface(
                io,
                Queue::Low,
                request,
                0x40,
                FixedSurface::VoltRailStatus,
            ),
            6 => transport.execute_with_scratch_for_fixed_surface(
                io,
                Queue::High,
                request,
                0x40,
                FixedSurface::VoltRailStatus,
            ),
            _ => unreachable!(),
        }
    }

    /// Closes raw `FAN_LOAD` bypass across all 7 public execution route combinations,
    /// payload lengths/flags/`bLoad` values, and both load/unload directions while
    /// keeping adjacent unit/function and VOLT fixed-surface RPCs functional.
    #[test]
    fn fan_load_raw_public_routes_refused_in_both_directions_and_adjacent_rpcs_work() {
        let (mut model, mut transport) = bound_ready(1, 1);
        let free_before = command_free(&transport);

        // Publish a legitimate call first so `last_execute_published()` starts `true`;
        // the immediately following refused raw `FAN_LOAD` must clear it.
        schedule_reply(&mut model, &transport, 0, 0, 0, 0);
        assert_eq!(
            transport.execute(&mut model, &mut hshub_update()),
            Ok(NvStatus::OK)
        );
        assert!(transport.last_execute_published());
        model.trace.clear();

        // 273 unique vectors: 7 public routes x (4 lengths >16 x 3 bLoad + 1 length 16) x 3 flags.
        let mut checked_vectors = 0usize;
        for route in 0..7 {
            for len in [16usize, 17, 20, 24, 32] {
                let b_loads: &[Option<u8>] = if len > 16 {
                    &[Some(0x00), Some(0x01), Some(0xff)]
                } else {
                    &[None]
                };
                for &b_load in b_loads {
                    for flags in [0x00u8, 0x04, 0xfc] {
                        let mut req = vec![0u8; len];
                        req[0] = flags;
                        req[1] = PMU_UNIT_FAN;
                        req[2] = PMU_FUNC_FAN_LOAD;
                        req[4] = 0x5a;
                        req[0xc] = 0xa5;
                        if let Some(b) = b_load {
                            req[0x10] = b;
                        }
                        let orig = req.clone();
                        assert_eq!(
                            dispatch_public_route(&mut transport, &mut model, route, &mut req),
                            Err(NOT_SUPPORTED),
                            "route={route} len={len} b_load={b_load:?} flags={flags:#x}"
                        );
                        assert_eq!(req, orig);
                        assert!(!transport.last_execute_published());
                        assert!(model.trace.is_empty());
                        checked_vectors += 1;
                    }
                }
            }
        }
        assert_eq!(checked_vectors, 273);

        // Edge shapes: short (<16) keeps `INVALID_ARGUMENT`, oversized and `flags & 3 != 0` keep `NOT_SUPPORTED`.
        for mut short in [vec![0, PMU_UNIT_FAN, PMU_FUNC_FAN_LOAD], vec![0u8; 15]] {
            short[1] = PMU_UNIT_FAN;
            short[2] = PMU_FUNC_FAN_LOAD;
            assert_eq!(
                transport.execute(&mut model, &mut short),
                Err(NvStatus::INVALID_ARGUMENT)
            );
            assert!(!transport.last_execute_published());
        }
        let mut oversized = vec![0u8; REQUEST_BYTES_LIMIT + 4];
        oversized[1] = PMU_UNIT_FAN;
        oversized[2] = PMU_FUNC_FAN_LOAD;
        assert_eq!(
            transport.execute(&mut model, &mut oversized),
            Err(NOT_SUPPORTED)
        );
        for low_flags in [1u8, 2, 3] {
            let mut req = build_pmu_fan_load_rpc(true);
            req[0] = low_flags;
            assert_eq!(transport.execute(&mut model, &mut req), Err(NOT_SUPPORTED));
        }
        assert_eq!(command_free(&transport), free_before);
        assert_eq!(transport.cancelled_mask, 0);
        assert!(!transport.is_fixed_surface_held(FixedSurface::VoltRailStatus));
        assert!(model.trace.is_empty());

        // Both directions against a live `Gv100CoolingSession` (`NotLoaded` raw load, then
        // acknowledged load, then `Loaded` raw unload) refuse all 7 routes and clear
        // `last_execute_published()`.
        let mut session = Gv100CoolingSession::new(&mut transport, &model).unwrap();
        assert_eq!(
            session.set_vbios(&mut transport, &model, ACTIVE_SCI_SUMMARY),
            Ok(())
        );
        for (raw_load, expected) in [(true, FREE_UNCONFIRMED), (false, HELD_CONFIRMED)] {
            if !raw_load {
                ack_load(&mut session, &mut transport, &mut model);
                assert!(transport.last_execute_published());
            }
            let pub_before = model.published_lpq.len();
            for route in 0..7 {
                let mut req = build_pmu_fan_load_rpc(raw_load);
                assert_eq!(
                    dispatch_public_route(&mut transport, &mut model, route, &mut req),
                    Err(NOT_SUPPORTED)
                );
                assert!(!transport.last_execute_published());
            }
            assert_eq!(session_tuple(&session, &transport, &model), expected);
            assert_eq!(model.published_lpq.len(), pub_before);
        }

        // Adjacent non-`FAN_LOAD` unit/func pairs still succeed on LPQ & HPQ, plus VOLT fixed surface.
        for (unit, func) in [(0x12u8, 0x00u8), (0x12, 0x02), (0x11, 0x01), (0x13, 0x01)] {
            let mut req = [0u8; 0x14];
            req[1] = unit;
            req[2] = func;
            schedule_reply(&mut model, &transport, 0, 0, 0, 0);
            assert_eq!(transport.execute(&mut model, &mut req), Ok(NvStatus::OK));
        }
        {
            let (mut hpq_model, mut hpq_t) = ready();
            hpq_model.registers.insert(HPQ_HEAD, 0);
            enqueue_raw(&mut hpq_model, &reply_message(1, (1, 1, 1, 0, 0, 0, 4)));
            let mut gated = EventModel::new(hpq_model);
            gated.auto_pass_when_queued = true;
            let mut req = [0u8; 0x14];
            req[1] = PMU_UNIT_FAN;
            req[2] = 0x00;
            assert_eq!(
                hpq_t.execute_on(&mut gated, Queue::High, &mut req),
                Ok(NvStatus::OK)
            );
        }
        schedule_reply(&mut model, &transport, 0, 0, 0, 0);
        assert_eq!(
            transport.execute_with_scratch_for_fixed_surface(
                &mut model,
                Queue::Low,
                &mut volt_rail_status_rpc(),
                crate::gpu::pmu_volt::VOLT_RAIL_STATUS_ENTRY_BYTES,
                FixedSurface::VoltRailStatus,
            ),
            Ok(NvStatus::OK)
        );
        assert_eq!(session_tuple(&session, &transport, &model), HELD_CONFIRMED);

        // Failed transport keeps `INVALID_STATE` precedence over `NOT_SUPPORTED`.
        transport.mark_failed();
        assert_eq!(
            transport.execute(&mut model, &mut build_pmu_fan_load_rpc(true)),
            Err(INVALID_STATE)
        );
    }

    /// End-to-end session eligibility, distinct load/unload diagnostics, ambiguous
    /// fresh passive unload, irregular reply controls (incl. `u32::MAX`), bounded
    /// IRQ-gated load/unload, and borrowed sharing with VOLT.
    #[test]
    fn gv100_cooling_session_eligibility_diagnostics_irregular_and_volt_sharing() {
        assert!(!core::mem::needs_drop::<Gv100CoolingSession>());

        let (model, mut transport) = bound_ready(1, 1);
        let def = Gv100CoolingSession::new(&mut transport, &model).unwrap();
        assert_eq!(def.vbios(&transport, &model), VbiosCoolingConfig::Unknown);
        assert_eq!(session_tuple(&def, &transport, &model), FREE_UNCONFIRMED);

        for (summary, expected_vbios) in [
            (VbiosFanTableSummary::default(), VbiosCoolingConfig::Unknown),
            (PASSIVE_SUMMARY, VbiosCoolingConfig::ConfirmedPassive),
            (
                ACTIVE_NON_SCI_SUMMARY,
                VbiosCoolingConfig::Active { sci_fan: false },
            ),
            (
                ACTIVE_SCI_SUMMARY,
                VbiosCoolingConfig::Active { sci_fan: true },
            ),
        ] {
            let (mut model, mut t, mut s) = new_configured_session(summary);
            let free_expected = if expected_vbios == VbiosCoolingConfig::ConfirmedPassive {
                FREE_PASSIVE
            } else {
                FREE_UNCONFIRMED
            };
            assert_eq!(s.vbios(&t, &model), expected_vbios);
            assert_eq!(session_tuple(&s, &t, &model), free_expected);

            // Pre-doorbell refusal via existing `FailDoorbell` -> `Rejected(0x40)`, zero LPQ publish.
            let mut fail_db = fail_doorbell(model);
            assert_eq!(
                s.load_pmu_fan(&mut t, &mut fail_db),
                PmuFanLoadReply::Rejected(INVALID_STATE.0)
            );
            model = fail_db.inner;
            assert!(model.published_lpq.is_empty());

            // Firmware non-OK full reply -> `Rejected(NOT_SUPPORTED.0)`, stays `NotLoaded`.
            rejected_load(&mut s, &mut t, &mut model);
            assert_eq!(s.ownership(&t, &model), Some(PmuFanOwnership::NotLoaded));

            // Full `AckOk` load -> `Loaded`; only `Active { sci_fan: true }` confirms cooling.
            ack_load(&mut s, &mut t, &mut model);
            assert_eq!(
                session_tuple(&s, &t, &model),
                if matches!(expected_vbios, VbiosCoolingConfig::Active { sci_fan: true }) {
                    HELD_CONFIRMED
                } else {
                    HELD_UNCONFIRMED
                }
            );

            // Short reply (`flags=2`) on unload -> `Err(0x8000_0000)` + `LoadUncertain`.
            schedule_reply(&mut model, &t, 2, 0, 0, 0);
            assert_eq!(s.unload_pmu_fan(&mut t, &mut model), Err(0x8000_0000));
            assert_eq!(session_tuple(&s, &t, &model), HELD_UNCERTAIN);

            // Clean `AckOk` unload releases ownership and restores passive confirmation if passive.
            ack_unload(&mut s, &mut t, &mut model);
            assert_eq!(session_tuple(&s, &t, &model), free_expected);
            assert_eq!(
                model.published_lpq,
                [(0x12, 1, 1), (0x12, 1, 1), (0x12, 1, 0), (0x12, 1, 0)]
            );
        }

        // Ambiguous unload from fresh `ConfirmedPassive` (`NotLoaded`) blocks passive confirmation
        // until acknowledged unload clears debt; pre-doorbell unload refusal leaves it free.
        {
            let (model, mut t, mut s) = new_configured_session(PASSIVE_SUMMARY);
            assert_eq!(session_tuple(&s, &t, &model), FREE_PASSIVE);
            let mut fail_db = fail_doorbell(model);
            assert_eq!(s.unload_pmu_fan(&mut t, &mut fail_db), Err(INVALID_STATE.0));
            let mut model = fail_db.inner;
            assert_eq!(session_tuple(&s, &t, &model), FREE_PASSIVE);
            model.checks = vec![TIMEOUT.0];
            assert_eq!(s.unload_pmu_fan(&mut t, &mut model), Err(0x8000_0065));
            assert_eq!(session_tuple(&s, &t, &model), HELD_UNCERTAIN);
            ack_unload(&mut s, &mut t, &mut model);
            assert_eq!(session_tuple(&s, &t, &model), FREE_PASSIVE);
        }

        // Newly irregular frames (bad checksum and bad number), including at `irregular_messages == u32::MAX`,
        // prevent BOTH load confirmation AND unload release, while a clean follow-up recovers cleanly.
        for (number_delta, bad, start_max) in [(0u16, 1u16, false), (1, 0, false), (0, 1, true)] {
            let (mut model, mut t, mut s) = new_configured_session(ACTIVE_SCI_SUMMARY);
            if start_max {
                t.irregular_messages = u32::MAX;
            }
            schedule_reply(&mut model, &t, 0, 0, number_delta, bad);
            assert_eq!(
                s.load_pmu_fan(&mut t, &mut model),
                PmuFanLoadReply::Uncertain(0x8000_0000)
            );
            assert_eq!(session_tuple(&s, &t, &model), HELD_UNCERTAIN);
            if start_max {
                assert_eq!(t.irregular_messages, u32::MAX);
            }
            ack_load(&mut s, &mut t, &mut model);
            assert_eq!(session_tuple(&s, &t, &model), HELD_CONFIRMED);
            schedule_reply(&mut model, &t, 0, 0, number_delta, bad);
            assert_eq!(s.unload_pmu_fan(&mut t, &mut model), Err(0x8000_0000));
            assert_eq!(session_tuple(&s, &t, &model), HELD_UNCERTAIN);
            ack_unload(&mut s, &mut t, &mut model);
            assert_eq!(session_tuple(&s, &t, &model), FREE_UNCONFIRMED);
        }

        // Borrowed sharing with VOLT fixed-surface timeout holding & late retirement.
        let (mut model, mut t, mut s) = new_configured_session(ACTIVE_SCI_SUMMARY);
        ack_load(&mut s, &mut t, &mut model);
        model.checks = vec![TIMEOUT.0];
        assert_eq!(
            t.execute_with_scratch_for_fixed_surface(
                &mut model,
                Queue::Low,
                &mut volt_rail_status_rpc(),
                crate::gpu::pmu_volt::VOLT_RAIL_STATUS_ENTRY_BYTES,
                FixedSurface::VoltRailStatus,
            ),
            Ok(TIMEOUT)
        );
        assert!(t.is_fixed_surface_held(FixedSurface::VoltRailStatus));
        assert_eq!(session_tuple(&s, &t, &model), HELD_CONFIRMED);
        model.reply_sequence = Some(2);
        schedule_reply(&mut model, &t, 0, 0, 0, 0);
        assert_eq!(
            t.try_acquire_fixed_surface(&mut model, FixedSurface::VoltRailStatus),
            Ok(NvStatus::OK)
        );
        assert!(!t.is_fixed_surface_held(FixedSurface::VoltRailStatus));
        assert_eq!(session_tuple(&s, &t, &model), HELD_CONFIRMED);
        ack_unload(&mut s, &mut t, &mut model);
        assert_eq!(session_tuple(&s, &t, &model), FREE_UNCONFIRMED);

        // Gated `EventModel` IRQ path with explicit IRQ re-arm and finite timeout bounds.
        let (mut gated, t_gated) = EventModel::gated();
        let mut t_gated = std::boxed::Box::new(t_gated);
        gated.inner.fan_binding = Some((
            Some(&*t_gated),
            PmuFanIdentity {
                gpu_id: 7,
                generation: 1,
            },
        ));
        let mut gs = Gv100CoolingSession::new(&mut t_gated, &gated).unwrap();
        assert_eq!(
            gs.set_vbios(&mut t_gated, &gated, ACTIVE_SCI_SUMMARY),
            Ok(())
        );
        gated.inner.checks = vec![TIMEOUT.0];
        schedule_reply(&mut gated.inner, &t_gated, 0, 0, 0, 0);
        assert_eq!(
            gs.load_pmu_fan(&mut t_gated, &mut gated),
            PmuFanLoadReply::AckOk
        );
        assert_eq!(gated.irqstat, 0);
        assert_eq!(session_tuple(&gs, &t_gated, &gated), HELD_CONFIRMED);
        gated.irqstat = pmu_irq_service::BIT_MESSAGE;
        gated.inner.checks = vec![TIMEOUT.0];
        schedule_reply(&mut gated.inner, &t_gated, 0, 0, 0, 0);
        assert_eq!(gs.unload_pmu_fan(&mut t_gated, &mut gated), Ok(()));
        assert_eq!(gated.irqstat, 0);
        assert_eq!(session_tuple(&gs, &t_gated, &gated), FREE_UNCONFIRMED);
    }

    #[test]
    fn orphaned_fan_load_timeout_retains_ownership_after_falcon_halt() {
        let (mut model, mut transport) = {
            let (mut model, mut transport, mut startup) =
                new_configured_session(ACTIVE_SCI_SUMMARY);
            model.checks = vec![TIMEOUT.0];
            assert_eq!(
                startup.load_pmu_fan(&mut transport, &mut model),
                PmuFanLoadReply::Uncertain(0x8000_0000 | TIMEOUT.0)
            );
            assert_eq!(model.published_lpq, [(0x12, 1, 1)]);
            (model, transport)
        };
        let cancelled = transport.cancelled_offset(1).expect("published fan load");
        let free_before = command_free(&transport);

        // The startup handle is gone. A halt is not a clean fan unload or reply retirement.
        transport.mark_falcon_halted();
        assert!(transport.is_falcon_halted());
        let mut rollback = Gv100CoolingSession::new(&mut transport, &model).unwrap();
        assert_eq!(session_tuple(&rollback, &transport, &model), HELD_UNCERTAIN);
        model.trace.clear();
        assert_eq!(
            rollback.unload_pmu_fan(&mut transport, &mut model),
            Err(INVALID_STATE.0)
        );
        assert!(model.trace.is_empty());
        assert_eq!(transport.cancelled_offset(1), Some(cancelled));
        assert_eq!(command_free(&transport), free_before);
        assert_eq!(session_tuple(&rollback, &transport, &model), HELD_UNCERTAIN);

        transport.shut_down();
        let newer = bound_model(&transport, 1, 2);
        assert!(Gv100CoolingSession::new(&mut transport, &newer).is_none());
        assert_eq!(session_tuple(&rollback, &transport, &model), HELD_UNCERTAIN);
    }

    /// Peers, transport identity (including pointer-ignoring providers and same-storage
    /// `*transport = Transport::default()` rollover), live/failed conflict rejection,
    /// `shut_down()`/`receive_init()` (`Ok` and `Err` `init_done`) boundaries, immediate
    /// commit on `new`, and stale-provider protection before and after first writes.
    #[test]
    fn fan_session_identity_peers_rollover_boundaries_and_stale_provider_protection() {
        let (mut io_a, mut a) = bound_ready(1, 1);
        let (mut io_b, mut b) = bound_ready(2, 1);
        assert!(Gv100CoolingSession::new(&mut a, &io_b).is_none());
        assert!(Gv100CoolingSession::new(&mut b, &io_a).is_none());

        // Peers share one authoritative state; ephemeral handle drop leaves `Loaded` intact.
        let mut handle_a = Gv100CoolingSession::new(&mut a, &io_a).unwrap();
        let handle_b = Gv100CoolingSession::new(&mut a, &io_a).unwrap();
        assert_eq!(
            handle_a.set_vbios(&mut a, &io_a, ACTIVE_SCI_SUMMARY),
            Ok(())
        );
        assert_eq!(
            handle_b.vbios(&a, &io_a),
            VbiosCoolingConfig::Active { sci_fan: true }
        );
        ack_load(&mut handle_a, &mut a, &mut io_a);
        {
            let ephemeral = Gv100CoolingSession::new(&mut a, &io_a).unwrap();
            assert_eq!(session_tuple(&ephemeral, &a, &io_a), HELD_CONFIRMED);
        }
        let handle_c = Gv100CoolingSession::new(&mut a, &io_a).unwrap();
        for h in [&handle_a, &handle_b, &handle_c] {
            assert_eq!(session_tuple(h, &a, &io_a), HELD_CONFIRMED);
        }

        // Foreign transport, crossed halves, and a pointer-ignoring provider returning the same
        // `PmuFanIdentity` on distinct transport `b` (caught by `transport_id`) all fail closed.
        let mut lax_io_b = bound_model(&b, 1, 1);
        lax_io_b.fan_binding = Some((
            None,
            PmuFanIdentity {
                gpu_id: 1,
                generation: 1,
            },
        ));
        assert_unbound_and_rejected(&mut handle_a, &mut b, &mut io_b);
        assert_unbound_and_rejected(&mut handle_a, &mut b, &mut io_a);
        assert_unbound_and_rejected(&mut handle_a, &mut a, &mut io_b);
        assert_unbound_and_rejected(&mut handle_a, &mut b, &mut lax_io_b);
        assert_eq!(session_tuple(&handle_a, &a, &io_a), HELD_CONFIRMED);

        // Live queue refuses conflicting newer same-GPU `(1, 2)` AND newer foreign-GPU `(2, 2)`
        // without discarding `handle_a`'s held `Loaded` record or making it appear free.
        for (gpu_id, generation) in [(1u32, 2u64), (2, 2)] {
            let conflict_io = bound_model(&a, gpu_id, generation);
            assert!(Gv100CoolingSession::new(&mut a, &conflict_io).is_none());
            assert_eq!(
                session_tuple(&handle_a, &a, &conflict_io),
                UNBOUND_FAIL_CLOSED
            );
            assert_eq!(session_tuple(&handle_a, &a, &io_a), HELD_CONFIRMED);
        }

        // `mark_failed()` revokes active confirmation while keeping held debt & blocking rollover
        // even after `shut_down()`, while same-identity peers still observe `HELD_UNCONFIRMED`.
        a.mark_failed();
        let failed_peer = Gv100CoolingSession::new(&mut a, &io_a).unwrap();
        assert_eq!(session_tuple(&failed_peer, &a, &io_a), HELD_UNCONFIRMED);
        assert_eq!(
            handle_a.unload_pmu_fan(&mut a, &mut io_a),
            Err(INVALID_STATE.0)
        );
        a.shut_down();
        let newer_after_fail = bound_model(&a, 1, 2);
        assert!(Gv100CoolingSession::new(&mut a, &newer_after_fail).is_none());
        assert_eq!(session_tuple(&handle_a, &a, &io_a), HELD_UNCONFIRMED);

        // Same-storage `*transport = Transport::default()` replacement at identical address even
        // with unchanged `(gpu_id, generation)` invalidates old handles via fresh `transport_id`.
        *a = Transport::default();
        assert_unbound_and_rejected(&mut handle_a, &mut a, &mut io_a);
        let fresh_after_replace = Gv100CoolingSession::new(&mut a, &io_a).unwrap();
        assert_eq!(
            session_tuple(&fresh_after_replace, &a, &io_a),
            FREE_UNCONFIRMED
        );

        // `shut_down()` -> `receive_init()` with BOTH `Ok(())` and `Err(INVALID_STATE)` `init_done`:
        // - consumes rollover permission BEFORE any fan op so `new(G2)` as the literal first call
        //   returns `None`,
        // - downgrades `Loaded` -> `LoadUncertain` BEFORE `ready = true` becomes visible.
        for fail_cb in [None, Some(INVALID_STATE)] {
            let (mut io, mut t, mut s) = new_configured_session(ACTIVE_SCI_SUMMARY);
            ack_load(&mut s, &mut t, &mut io);
            t.shut_down();
            assert!(!t.is_ready() && !t.has_failed());
            assert_eq!(session_tuple(&s, &t, &io), HELD_UNCONFIRMED);
            assert_eq!(s.unload_pmu_fan(&mut t, &mut io), Err(NOT_READY.0));

            io.fail_init_done = fail_cb;
            let expected = fail_cb.map_or(Ok(NvStatus::OK), Err);
            assert_eq!(reinit_model(&mut io, &mut t), expected);
            assert!(t.is_ready());

            // Very first fan op after reactivation: conflicting `new(G2)` must fail for both GPUs.
            for gpu_id in [1u32, 2] {
                let g2_io = bound_model(&t, gpu_id, 2);
                assert!(Gv100CoolingSession::new(&mut t, &g2_io).is_none());
            }
            assert_eq!(session_tuple(&s, &t, &io), HELD_UNCERTAIN);

            // Fresh `AckOk` load re-confirms on the reactivated queue.
            ack_load(&mut s, &mut t, &mut io);
            assert_eq!(session_tuple(&s, &t, &io), HELD_CONFIRMED);
        }

        // Valid shutdown-interval rollover (`shut_down()` -> `new(G2)` before `receive_init()`)
        // for both same-GPU `(1, 2)` and foreign-GPU `(2, 2)`, immediate commit on `new` before
        // any G2 write, and stale G1 provider refusal before and after G2 writes.
        for next_gpu in [1u32, 2] {
            let (mut io_g1, mut t, mut g1) = new_configured_session(ACTIVE_SCI_SUMMARY);
            ack_load(&mut g1, &mut t, &mut io_g1);
            t.shut_down();

            // Lower or equal generation stays refused even in the shutdown interval.
            for (gpu_id, generation) in [(1u32, 0u64), (2, 1)] {
                let bad_io = bound_model(&t, gpu_id, generation);
                assert!(Gv100CoolingSession::new(&mut t, &bad_io).is_none());
            }

            let mut io_g2 = bound_model(&t, next_gpu, 2);
            let mut g2 = Gv100CoolingSession::new(&mut t, &io_g2).unwrap();
            assert_eq!(session_tuple(&g2, &t, &io_g2), FREE_UNCONFIRMED);

            // Rollover permission consumed immediately on bind: G3 refused until next shutdown.
            let io_g3 = bound_model(&t, next_gpu, 3);
            assert!(Gv100CoolingSession::new(&mut t, &io_g3).is_none());

            // BEFORE any G2 write: stale G1 provider cannot construct, query, mutate, or publish.
            assert!(Gv100CoolingSession::new(&mut t, &io_g1).is_none());
            assert_unbound_and_rejected(&mut g1, &mut t, &mut io_g1);

            // Pre-init `set_vbios` + `receive_init` preserves G2's `Active` + `NotLoaded`.
            assert_eq!(g2.set_vbios(&mut t, &io_g2, ACTIVE_SCI_SUMMARY), Ok(()));
            assert_eq!(reinit_model(&mut io_g2, &mut t), Ok(NvStatus::OK));
            assert_eq!(session_tuple(&g2, &t, &io_g2), FREE_UNCONFIRMED);
            ack_load(&mut g2, &mut t, &mut io_g2);
            assert_eq!(session_tuple(&g2, &t, &io_g2), HELD_CONFIRMED);

            // Stale G1 provider still cannot erase G2's live `Loaded` state.
            assert_unbound_and_rejected(&mut g1, &mut t, &mut io_g1);
            assert_eq!(session_tuple(&g2, &t, &io_g2), HELD_CONFIRMED);
        }

        // Confirmed passive (`NotLoaded`) stays authorized across `mark_failed()` and `shut_down()`,
        // while `set_vbios` to `Active` on an unready transport refuses load with `NOT_READY`.
        let (io, mut t, passive) = new_configured_session(PASSIVE_SUMMARY);
        assert_eq!(session_tuple(&passive, &t, &io), FREE_PASSIVE);
        t.mark_failed();
        assert_eq!(session_tuple(&passive, &t, &io), FREE_PASSIVE);
        t.shut_down();
        assert_eq!(session_tuple(&passive, &t, &io), FREE_PASSIVE);

        let (mut io_u, mut u, mut p_u) = new_configured_session(PASSIVE_SUMMARY);
        u.shut_down();
        assert_eq!(p_u.set_vbios(&mut u, &io_u, ACTIVE_SCI_SUMMARY), Ok(()));
        assert_eq!(
            p_u.load_pmu_fan(&mut u, &mut io_u),
            PmuFanLoadReply::Rejected(NOT_READY.0)
        );
        assert_eq!(session_tuple(&p_u, &u, &io_u), FREE_UNCONFIRMED);
    }

    /// Same-class SCI cooler retarget, unchanged-SCI policy/target mask changes,
    /// non-resurrection on switch-back, cross-class reclassifications, and reload
    /// behavior from held states.
    #[test]
    fn fan_session_same_class_retarget_and_reclassification_invalidation() {
        for (start, changed) in [
            (ACTIVE_SCI_SUMMARY, ACTIVE_SCI_SLOT1_SUMMARY),
            (verified_summary(3, 1, 1, 1), verified_summary(3, 2, 1, 1)),
            (verified_summary(7, 3, 3, 1), verified_summary(7, 3, 5, 1)),
        ] {
            assert_eq!(
                VbiosCoolingConfig::from_summary(start),
                VbiosCoolingConfig::Active { sci_fan: true }
            );
            assert_eq!(
                VbiosCoolingConfig::from_summary(changed),
                VbiosCoolingConfig::Active { sci_fan: true }
            );
            let (mut io, mut t, mut s) = new_configured_session(start);
            let mut peer = Gv100CoolingSession::new(&mut t, &io).unwrap();
            ack_load(&mut s, &mut t, &mut io);
            assert_eq!(session_tuple(&peer, &t, &io), HELD_CONFIRMED);

            // Identical summary repeat keeps `Loaded` and confirmation intact.
            assert_eq!(peer.set_vbios(&mut t, &io, start), Ok(()));
            assert_eq!(session_tuple(&s, &t, &io), HELD_CONFIRMED);

            // Changed summary downgrades `Loaded` -> `LoadUncertain` while retaining teardown debt.
            assert_eq!(s.set_vbios(&mut t, &io, changed), Ok(()));
            assert_eq!(session_tuple(&s, &t, &io), HELD_UNCERTAIN);
            assert_eq!(session_tuple(&peer, &t, &io), HELD_UNCERTAIN);

            // Switching back to `start` never resurrects the invalidated ACK.
            assert_eq!(s.set_vbios(&mut t, &io, start), Ok(()));
            assert_eq!(session_tuple(&s, &t, &io), HELD_UNCERTAIN);

            // Rejected reload preserves `LoadUncertain`; fresh `AckOk` re-confirms.
            rejected_load(&mut s, &mut t, &mut io);
            assert_eq!(session_tuple(&s, &t, &io), HELD_UNCERTAIN);
            ack_load(&mut s, &mut t, &mut io);
            assert_eq!(session_tuple(&peer, &t, &io), HELD_CONFIRMED);
        }

        // Cross-class transitions and held reload outcomes.
        let (mut io, mut t, mut s) = new_configured_session(ACTIVE_NON_SCI_SUMMARY);
        ack_load(&mut s, &mut t, &mut io);
        assert_eq!(session_tuple(&s, &t, &io), HELD_UNCONFIRMED);
        assert_eq!(s.set_vbios(&mut t, &io, ACTIVE_SCI_SUMMARY), Ok(()));
        assert_eq!(session_tuple(&s, &t, &io), HELD_UNCERTAIN);
        ack_load(&mut s, &mut t, &mut io);
        assert_eq!(session_tuple(&s, &t, &io), HELD_CONFIRMED);

        let mut peer = Gv100CoolingSession::new(&mut t, &io).unwrap();
        for next in [VbiosFanTableSummary::default(), ACTIVE_SCI_SUMMARY] {
            assert_eq!(peer.set_vbios(&mut t, &io, next), Ok(()));
            assert_eq!(session_tuple(&s, &t, &io), HELD_UNCERTAIN);
        }
        ack_load(&mut s, &mut t, &mut io);
        assert_eq!(session_tuple(&s, &t, &io), HELD_CONFIRMED);

        rejected_load(&mut s, &mut t, &mut io);
        assert_eq!(session_tuple(&s, &t, &io), HELD_CONFIRMED);
        schedule_reply(&mut io, &t, 2, 0, 0, 0);
        assert_eq!(
            s.load_pmu_fan(&mut t, &mut io),
            PmuFanLoadReply::Uncertain(0x8000_0000)
        );
        assert_eq!(session_tuple(&s, &t, &io), HELD_UNCERTAIN);
        ack_load(&mut s, &mut t, &mut io);

        assert_eq!(s.set_vbios(&mut t, &io, PASSIVE_SUMMARY), Ok(()));
        assert_eq!(session_tuple(&s, &t, &io), HELD_UNCERTAIN);
        ack_unload(&mut s, &mut t, &mut io);
        assert_eq!(session_tuple(&s, &t, &io), FREE_PASSIVE);
    }
}

#[test]
fn consumed_reply_head_read_failure_retires_command_memory() {
    struct FailCommandHead {
        inner: Model,
        cmd_head_reg: u32,
        reads: u32,
    }
    impl Io for FailCommandHead {
        type Timeout = ();
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset == self.cmd_head_reg {
                self.reads += 1;
                if self.reads == 4 {
                    return Err(NvStatus(0xffff));
                }
            }
            self.inner.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.inner.write32(offset, value)
        }
        fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
            self.inner.surface_read(offset, out)
        }
        fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
            self.inner.surface_write(offset, bytes)
        }
        fn bus_flush(&mut self) -> Result<(), NvStatus> {
            self.inner.bus_flush()
        }
        fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus> {
            self.inner.timeout_start()
        }
        fn timeout_check(
            &mut self,
            timeout: &mut Self::Timeout,
            line: u32,
        ) -> Result<NvStatus, NvStatus> {
            self.inner.timeout_check(timeout, line)
        }
        fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
            self.inner.interrupt_pass()
        }
        fn init_done(&mut self) -> Result<(), NvStatus> {
            self.inner.init_done()
        }
        fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus> {
            self.inner.gpu_section(begin)
        }
        fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus> {
            self.inner.falcon_lookup(falcon)
        }
    }

    let (mut model, mut transport) = ready();
    let before = command_free(&transport);
    model.replies.push((1, 1, 1, 0, 0, 0, 4));
    let mut io = FailCommandHead {
        inner: model,
        cmd_head_reg: transport.command_head(Queue::Low),
        reads: 0,
    };
    let mut rpc = hshub_update();
    assert_eq!(transport.execute(&mut io, &mut rpc), Err(NvStatus(0xffff)));
    assert_eq!(command_free(&transport), before);
    assert_eq!(transport.cancelled_mask, 0);
}

#[test]
fn completed_commands_advance_sequence_cursor() {
    let (mut model, mut transport) = ready();
    model.replies = vec![
        (1, 1, 1, 0, 0, 0, 4),
        (2, 2, 2, 0, 0, 0, 4),
        (3, 3, 3, 0, 0, 0, 4),
    ];
    for expected_seq in [1u8, 2, 3] {
        let mut rpc = hshub_update();
        assert_eq!(transport.execute(&mut model, &mut rpc), Ok(NvStatus::OK));
        let slot = (model.registers[&LPQ_HEAD] + ELEMENTS - 1) % ELEMENTS;
        assert_eq!(model.element(slot)[0xb], expected_seq);
        assert_eq!(transport.last_sequence, expected_seq);
    }
}

#[test]
fn receive_rejects_invalid_queue_index_without_advancing_tail_or_replaying() {
    let push_event = |model: &mut Model, number: u16| {
        enqueue_raw(
            model,
            &message_element(0x13, 24, 20, 0x13, 1, 0, 0, number, 0),
        );
    };

    for bad_head in [u32::MAX, ELEMENTS] {
        let (model, mut transport) = ready();
        let mut io = EventModel::new(model);
        for num in 1..=17u16 {
            push_event(&mut io.inner, num);
            assert_eq!(transport.receive(&mut io, &mut []), Ok(()));
        }
        push_event(&mut io.inner, 18);
        let head = io.inner.registers[&MSGQ_HEAD];
        // Genuine event takes 3 MSGQ_HEAD reads (entry, post-tail, body); 4th read is empty-ring check.
        io.inner.read_overrides.extend([
            (MSGQ_HEAD, Ok(head)),
            (MSGQ_HEAD, Ok(head)),
            (MSGQ_HEAD, Ok(head)),
            (MSGQ_HEAD, Ok(bad_head)),
        ]);
        assert_eq!(transport.receive(&mut io, &mut []), Err(INVALID_STATE));
        assert_eq!(
            io.inner.registers[&MSGQ_TAIL],
            io.inner.registers[&MSGQ_HEAD]
        );
        assert_eq!(io.events.len(), 18);
    }

    // Out-of-range tail, discordant second MSGQ_TAIL, or invalid/empty MSGQ_HEAD refuses cleanly.
    for overrides in [
        vec![(MSGQ_HEAD, Ok(ELEMENTS)), (MSGQ_TAIL, Ok(ELEMENTS))],
        vec![(MSGQ_TAIL, Ok(u32::MAX))],
        vec![(MSGQ_TAIL, Ok(1)), (MSGQ_TAIL, Ok(5))],
        vec![(MSGQ_HEAD, Ok(2)), (MSGQ_HEAD, Ok(ELEMENTS))],
        vec![(MSGQ_HEAD, Ok(2)), (MSGQ_HEAD, Ok(1))],
        vec![
            (MSGQ_HEAD, Ok(2)),
            (MSGQ_HEAD, Ok(2)),
            (MSGQ_HEAD, Ok(u32::MAX)),
        ],
    ] {
        let (model, mut transport) = ready();
        let mut io = EventModel::new(model);
        push_event(&mut io.inner, 1);
        let tail = io.inner.registers[&MSGQ_TAIL];
        io.inner.read_overrides.extend(overrides);
        assert_eq!(transport.receive(&mut io, &mut []), Err(INVALID_STATE));
        assert_eq!(io.inner.registers[&MSGQ_TAIL], tail);
        assert_eq!(io.events.len(), 0);
    }

    // Advancing MSGQ_HEAD (2, 3, 4) across the three reads with a stable tail succeeds.
    let (model, mut transport) = ready();
    let mut io = EventModel::new(model);
    for num in 1..=3u16 {
        push_event(&mut io.inner, num);
    }
    io.inner
        .read_overrides
        .extend([(MSGQ_HEAD, Ok(2)), (MSGQ_HEAD, Ok(3)), (MSGQ_HEAD, Ok(4))]);
    assert_eq!(transport.receive(&mut io, &mut []), Ok(()));
    assert_eq!(io.inner.registers[&MSGQ_TAIL], 4);
    assert_eq!(io.events.len(), 3);
}

#[test]
fn pri_fault_and_bus_loss_reads_fail_closed_across_msgq_and_command_head() {
    // receive_init: PRI fault and bus loss return Err(INVALID_STATE), while a
    // valid non-zero tail still returns Ok(INVALID_STATE).
    for fault in [u32::MAX, 0xbad0_0001, 0xbadf_ffff] {
        let mut model = Model::new(fault);
        let mut transport = Transport::default();
        assert_eq!(transport.receive_init(&mut model), Err(INVALID_STATE));
        assert!(!transport.is_ready());
        assert!(!transport.has_failed());
    }
    {
        let mut model = Model::new(1);
        let mut transport = Transport::default();
        assert_eq!(transport.receive_init(&mut model), Ok(INVALID_STATE));
        assert!(!transport.is_ready());
    }

    // receive: PRI error words on MSGQ_HEAD and MSGQ_TAIL fail closed without
    // advancing tail; a faulted MSGQ_HEAD skips the subsequent MSGQ_TAIL read.
    for (overrides, expect_tail_read) in [
        (vec![(MSGQ_HEAD, Ok(0xbadf_ffff))], false),
        (vec![(MSGQ_TAIL, Ok(0xbad0_0000))], true),
    ] {
        let (model, mut transport) = ready();
        let mut io = EventModel::new(model);
        let head = io.inner.registers[&MSGQ_HEAD];
        let tail = io.inner.registers[&MSGQ_TAIL];
        let trace_start = io.inner.trace.len();
        io.inner.read_overrides.extend(overrides);
        assert_eq!(transport.receive(&mut io, &mut []), Err(INVALID_STATE));
        assert_eq!(io.inner.registers[&MSGQ_TAIL], tail);
        assert_eq!(io.events.len(), 0);
        let expected_trace = if expect_tail_read {
            vec![
                format!("r:{MSGQ_HEAD:x}:{head:x}"),
                format!("r:{MSGQ_TAIL:x}:bad00000"),
            ]
        } else {
            vec![format!("r:{MSGQ_HEAD:x}:badfffff")]
        };
        assert_eq!(&io.inner.trace[trace_start..], expected_trace.as_slice());
    }

    // retire: PRI fault or bus loss on command head fails closed without
    // calling Elements::advance with the fault word.
    for fault in [u32::MAX, 0xbad0_5040] {
        let (mut model, mut transport) = ready();
        model.registers.insert(LPQ_HEAD, 0);
        let slot = Slot {
            queue: Queue::Low,
            index: 0,
            heap_offset: 0,
        };
        transport.elements[Queue::Low as usize] = Elements {
            in_use: Elements::bit(0) | Elements::bit(2),
            tail: 0,
        };
        model.read_overrides.push_back((LPQ_HEAD, Ok(fault)));
        assert_eq!(transport.retire(&mut model, slot), Err(INVALID_STATE));
        assert_eq!(transport.elements[Queue::Low as usize].tail, 0);
    }

    // publish: fails closed on the first or second faulted head read without
    // issuing subsequent redundant reads.
    for fault in [u32::MAX, 0xbad0_0001] {
        for (overrides, expected_reads) in [
            (vec![(LPQ_HEAD, Ok(fault))], 1usize),
            (vec![(LPQ_HEAD, Ok(0)), (LPQ_HEAD, Ok(fault))], 2usize),
        ] {
            let (mut model, mut transport) = ready();
            model.read_overrides.extend(overrides);
            let mut rpc = [0u8; 0x18];
            rpc[1] = pmu_volt::UNIT_VOLT;
            rpc[2] = pmu_volt::FUNC_VOLT_SET_VOLTAGE;
            assert_eq!(transport.execute(&mut model, &mut rpc), Err(INVALID_STATE));
            let head_reads = model
                .trace
                .iter()
                .filter(|line| line.starts_with(&format!("r:{LPQ_HEAD:x}:")))
                .count();
            assert_eq!(head_reads, expected_reads);
        }
    }
}

#[test]
fn failed_third_head_read_or_tail_store_preserves_sequence_bookkeeping() {
    for (fault, want) in [
        (Some(Ok(u32::MAX)), INVALID_STATE),
        (Some(Err(NvStatus(0x999))), NvStatus(0x999)),
        (None, NvStatus(0x999)),
    ] {
        let (mut model, mut transport) = ready();
        model.replies.push((1, 1, 1, 0, 0, 0, 4));
        if let Some(third_head) = fault {
            model.read_overrides.extend([
                (MSGQ_HEAD, Ok(2)),
                (MSGQ_HEAD, Ok(2)),
                (MSGQ_HEAD, third_head),
            ]);
        } else {
            model.fail_tail_write = true;
        }
        let mut rpc = [0u8; 0x18];
        rpc[1] = pmu_volt::UNIT_VOLT;
        rpc[2] = pmu_volt::FUNC_VOLT_SET_VOLTAGE;
        assert_eq!(transport.execute(&mut model, &mut rpc), Err(want));
        assert_eq!(model.registers[&MSGQ_TAIL], 1);
        assert!(transport.has_unretired_voltage_set());
        assert_eq!(
            (transport.next_number, transport.irregular_messages),
            (1, 0)
        );

        assert_eq!(transport.receive(&mut model, &mut []), Ok(()));
        assert_eq!(model.registers[&MSGQ_TAIL], 2);
        assert!(!transport.has_unretired_voltage_set());
        assert_eq!(
            (transport.next_number, transport.irregular_messages),
            (2, 0)
        );
    }

    // An event with the wrong number: an empty queue at the third head, then a failed tail store
    // for a rejected event, one longer than its size, and one that would be taken.
    for (size, length, third_head, want) in [
        (24, 20, 1, INVALID_STATE),
        (24, 60, 2, NvStatus(0x999)),
        (8, 20, 2, NvStatus(0x999)),
        (24, 20, 2, NvStatus(0x999)),
    ] {
        let (mut model, mut transport) = ready();
        enqueue_raw(
            &mut model,
            &message_element(0x13, size, length, 0x13, 1, 0, 0, 9, 0),
        );
        transport.irregular_messages = 5;
        model.read_overrides.extend([
            (MSGQ_HEAD, Ok(2)),
            (MSGQ_HEAD, Ok(2)),
            (MSGQ_HEAD, Ok(third_head)),
        ]);
        model.fail_tail_write = third_head == 2;
        assert_eq!(transport.receive(&mut model, &mut []), Err(want));
        assert_eq!(
            (
                transport.next_number,
                transport.irregular_messages,
                transport.execute_irregular,
                transport.rejected_messages,
                model.registers[&MSGQ_TAIL],
            ),
            (1, 5, false, 0, 1)
        );
    }
}

#[test]
fn publish_rejects_a_discordant_occupied_or_out_of_range_command_head() {
    for case in [0usize, 1, 2, 3] {
        let (mut model, mut transport) = ready();
        model.checks = vec![TIMEOUT.0, TIMEOUT.0];
        let mut first = [0u8; 0x18];
        first[1] = 0x18;
        first[2] = 0x16;
        let held = model.registers[&LPQ_HEAD];
        assert_eq!(transport.execute(&mut model, &mut first), Ok(TIMEOUT));
        let next = (held + 1) % ELEMENTS;
        assert_eq!(model.registers[&LPQ_HEAD], next);
        let original = model.element(held).to_vec();
        match case {
            0 => model.read_overrides.extend([
                (LPQ_HEAD, Ok(next)),
                (LPQ_HEAD, Ok(held)),
                (LPQ_HEAD, Ok(next)),
            ]), // second != index (isolated from third != index)
            1 => model.read_overrides.extend([
                (LPQ_HEAD, Ok(next)),
                (LPQ_HEAD, Ok(next)),
                (LPQ_HEAD, Ok(held)),
            ]), // third != index
            2 => model.read_overrides.extend([
                (LPQ_HEAD, Ok(held)),
                (LPQ_HEAD, Ok(held)),
                (LPQ_HEAD, Ok(held)),
            ]), // occupied
            _ => model.read_overrides.extend([(LPQ_HEAD, Ok(ELEMENTS))]), // out-of-range
        }
        let mut second = [0u8; 0x18];
        second[1] = 0x18;
        second[2] = 0x17;
        assert_eq!(
            transport.execute(&mut model, &mut second),
            Err(INVALID_STATE)
        );
        assert_eq!(model.element(held), original.as_slice());
        assert_eq!(model.registers[&LPQ_HEAD], next);
    }

    // Three equal out-of-range HPQ_HEAD reads (ELEMENTS) isolate index >= ELEMENTS
    // without aliasing a busy slot or panicking the model (without the bound, HPQ_OFFSET +
    // 16 * COMMAND_ELEMENT lands on LPQ slot 0).
    let (mut model, mut transport) = ready();
    model.registers.insert(HPQ_HEAD, ELEMENTS);
    model.checks = vec![TIMEOUT.0];
    let low0 = model.element(0).to_vec();
    let mut rpc = hshub_update();
    assert_eq!(
        transport.execute_on(&mut model, Queue::High, &mut rpc),
        Err(INVALID_STATE)
    );
    assert_eq!(model.element(0), low0.as_slice());
    assert_eq!(model.registers[&HPQ_HEAD], ELEMENTS);
}

#[test]
fn poll_keeps_completed_command_on_later_error_and_reports_falcon_halt() {
    for (checks, pass) in [(vec![], 1), (vec![TIMEOUT.0], 2)] {
        let (mut m, mut t) = ready();
        (m.trailing, m.checks, m.replies) = (1, checks, vec![(pass, 1, 1, 0, 0, 0, 4)]);
        assert_eq!(t.execute(&mut m, &mut hshub_update()), Ok(NvStatus::OK));
        assert_eq!(t.settled_receive_error(), Some(NOT_SUPPORTED));
        // A clean follow-up call resets the per-execution settled-receive error.
        let tail = m.registers[&MSGQ_TAIL];
        (m.trailing, m.passes, m.checks) = (0, 0, vec![]);
        m.replies = vec![(1, tail, 1, 0, 0, 0, 4)];
        assert_eq!(t.execute(&mut m, &mut hshub_update()), Ok(NvStatus::OK));
        assert_eq!(t.settled_receive_error(), None);
    }
    // Gated path: a rejected trailing frame returns Ok(()), writes IRQSCLR, and re-raises via IRQSSET.
    let (mut g, mut t) = EventModel::gated();
    enqueue_raw(
        &mut g.inner,
        &message_element(0x0f, 24, 20, 0x0f, 4, 1, 0, 1, 0),
    );
    enqueue_raw(
        &mut g.inner,
        &message_element(0x03, 49, 20, 0x03, 0, 0, 0, 2, 0),
    );
    assert_eq!(t.execute(&mut g, &mut hshub_update()), Ok(NvStatus::OK));
    assert_eq!(g.irqsclr_writes, [pmu_irq_service::BIT_MESSAGE]);
    assert_eq!(g.irqstat, pmu_irq_service::BIT_MESSAGE);
    assert_eq!(t.settled_receive_error(), None);

    // Gated path: non-halt trailing unit-0 error skips IRQSCLR and preserves the error without cancelling.
    let (mut g, mut t) = EventModel::gated();
    (g.inner.trailing, g.inner.replies) = (1, vec![(1, 1, 1, 0, 0, 0, 4)]);
    assert_eq!(t.execute(&mut g, &mut hshub_update()), Err(NOT_SUPPORTED));
    assert!(g.irqsclr_writes.is_empty());
    assert_eq!(g.irqstat, pmu_irq_service::BIT_MESSAGE);
    assert_eq!((t.cancelled_mask, t.settled_receive_error()), (0, None));

    // Gated path: failed IRQSCLR after settlement preserves the error without cancelling.
    let (mut g, mut t) = EventModel::gated();
    (g.fail_irqsclr, g.inner.replies) = (true, vec![(1, 1, 1, 0, 0, 0, 4)]);
    assert_eq!(t.execute(&mut g, &mut hshub_update()), Err(INVALID_STATE));
    assert!(g.irqsclr_writes.is_empty());
    assert_eq!(g.irqstat, pmu_irq_service::BIT_MESSAGE);
    assert_eq!((t.cancelled_mask, t.settled_receive_error()), (0, None));

    // Gated path: mixed MESSAGE | HALT preserves the validated halt error over trailing unit-0.
    let (mut g, mut t) = EventModel::gated();
    (g.inner.trailing, g.inner.replies) = (1, vec![(1, 1, 1, 0, 0, 0, 4)]);
    g.irqstat = pmu_irq_service::BIT_MESSAGE | pmu_irq_service::BIT_HALT;
    g.halted_result = Err(INVALID_STATE);
    assert_eq!(t.execute(&mut g, &mut hshub_update()), Err(INVALID_STATE));
    assert_eq!(g.halted_calls, 1);
    assert!(g.irqsclr_writes.is_empty());
    assert_eq!(t.settled_receive_error(), None);
    for checks in [vec![0, TIMEOUT.0], vec![TIMEOUT.0, TIMEOUT.0]] {
        let (mut m, mut t) = ready();
        let n = command_free(&t) / 0x40;
        leave_unanswered(&mut m, &mut t, Queue::Low, n);
        (m.passes, m.reply_sequence, m.checks) = (0, Some(1), checks);
        m.replies = vec![(2, 1, 1, 0, 0, 0, 4), (3, 2, 2, 0, 0, 0, 4)];
        m.read_overrides.push_back((LPQ_HEAD, Err(NvStatus(0x999))));
        let out = t.execute_outcome(&mut m, &mut hshub_update());
        assert_eq!((out.status, out.published), (Err(NvStatus(0x999)), false));
    }
    // Active reply settles first, then a late cancelled reply's retirement fails in the same pass:
    // direct poll must propagate the retirement error without releasing retained voltage ownership.
    for fail_late_retire in [true, false] {
        let (mut m, mut t) = ready();
        m.registers.insert(HPQ_HEAD, 0);
        timeout_live_voltage(&mut m, &mut t);
        assert!(t.has_unretired_voltage_set() && t.cancelled_mask == (1 << 1));
        (m.passes, m.trailing, m.reply_sequence, m.checks) = (0, 1, Some(2), vec![TIMEOUT.0]);
        m.replies = vec![(1, 1, 1, 0, 0, 0, 4)];
        let late_slot = (MSGQ_OFFSET + 2 * MESSAGE_ELEMENT) as usize;
        m.surface[late_slot..late_slot + MESSAGE_ELEMENT as usize]
            .copy_from_slice(&reply_message(1, (1, 2, 2, 0, 0, 0, 4)));
        if fail_late_retire {
            m.read_overrides.push_back((LPQ_HEAD, Err(NvStatus(0x999))));
            assert_eq!(
                t.execute_on(&mut m, Queue::High, &mut hshub_update()),
                Err(NvStatus(0x999))
            );
            assert!(t.has_unretired_voltage_set());
            assert_eq!((t.cancelled_mask, t.settled_receive_error()), (0, None));
        } else {
            assert_eq!(
                t.execute_on(&mut m, Queue::High, &mut hshub_update()),
                Ok(NvStatus::OK)
            );
            assert!(!t.has_unretired_voltage_set());
            assert_eq!((t.cancelled_mask, t.settled_receive_error()), (0, None));
        }
    }
}
