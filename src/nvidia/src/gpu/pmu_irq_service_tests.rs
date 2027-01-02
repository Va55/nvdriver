extern crate std;
use super::*;
use crate::gpu::{
    pmu_events,
    pmu_fbq::{self, Queue, HPQ_HEAD, LPQ_HEAD, MSGQ_OFFSET},
    pmu_unload,
    wpr_blob::tests::sha256,
};
use std::{collections::BTreeMap, format, string::String, string::ToString, vec, vec::Vec};

/// Framebuffer addresses of the traced V100 (surface, buffer).
const SURFACE: u64 = 0x7_fdb9_8000;
const BUFFER: u64 = 0x7_fdf7_d000;
const SURFACE_MODEL_BYTES: usize = 0x1_0700;

/// (pass, head afterwards, bytes written into the surface).
type Delivery = (u32, u32, Vec<(usize, Vec<u8>)>);

/// The harness's register and surface model, driven by an oracle row.
pub(crate) struct Model {
    pub reads: BTreeMap<u32, Vec<u32>>,
    pub surface: Vec<u8>,
    pub trace: Vec<String>,
    pub checks: Vec<u32>,
    pub deliveries: Vec<Delivery>,
    pub passes: u32,
    pub tick: u32,
    pub handler_status: u32,
    pub reset_pending: bool,
    pub deferred_unmaps: u32,
    halt_result: Result<(), NvStatus>,
    fail_read: Option<u32>,
    fail_write: Option<u32>,
}

pub(crate) fn unhex(text: &str) -> Vec<u8> {
    (0..text.len() / 2)
        .map(|index| u8::from_str_radix(&text[2 * index..2 * index + 2], 16).unwrap())
        .collect()
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn number(text: &str) -> u32 {
    u32::from_str_radix(text, 16).unwrap()
}

/// `key=value` token of a row label.
pub(crate) fn field<'a>(label: &'a str, key: &str) -> Option<&'a str> {
    label
        .split(' ')
        .find_map(|token| token.strip_prefix(key)?.strip_prefix('='))
        .filter(|value| *value != "-" && !value.is_empty())
}

/// `offset=hex,offset=hex` surface writes.
pub(crate) fn writes(text: &str) -> Vec<(usize, Vec<u8>)> {
    text.split(',')
        .map(|item| {
            let (offset, bytes) = item.split_once('=').unwrap();
            (number(offset) as usize, unhex(bytes))
        })
        .collect()
}

/// `pass@head@writes;...`
pub(crate) fn deliveries(text: Option<&str>) -> Vec<Delivery> {
    text.map_or(Vec::new(), |text| {
        text.split(';')
            .map(|item| {
                let parts: Vec<&str> = item.split('@').collect();
                (number(parts[0]), number(parts[1]), writes(parts[2]))
            })
            .collect()
    })
}

pub(crate) fn statistics(transport: &Transport) -> String {
    let record = transport.statistics;
    format!(
        "{:x}:{:x}:{:x}:{:x}",
        record.count, record.total, record.shortest, record.longest
    )
}

impl Model {
    pub fn new(tail: u32, head: u32) -> Self {
        Self {
            reads: [
                (MSGQ_TAIL, vec![tail]),
                (MSGQ_HEAD, vec![head]),
                (LPQ_HEAD, vec![0]),
                (HPQ_HEAD, vec![0]),
                (IRQSTAT, vec![0x40]),
                (IRQMASK, vec![0x387d]),
                (IRQDEST, vec![0x1_0072]),
                (MAILBOX0, vec![0]),
                (EXTERNAL_ERROR, vec![0x8000_0005]),
                (pmu_unload::REG_1221FC, vec![0]),
                (pmu_unload::ENGINE_RESET_STATUS, vec![0x77]),
                (pmu_unload::ENGINE_RESET, vec![0]),
            ]
            .into(),
            surface: vec![0; SURFACE_MODEL_BYTES],
            trace: Vec::new(),
            checks: Vec::new(),
            deliveries: Vec::new(),
            passes: 0,
            tick: 0x1000,
            handler_status: 0,
            reset_pending: false,
            deferred_unmaps: 0,
            halt_result: Ok(()),
            fail_read: None,
            fail_write: None,
        }
    }

    fn queued_init(status: u8) -> Self {
        let mut model = Self::new(0, 1);
        let mut init = [0u8; 0x40];
        init[0] = 0x0f;
        init[1] = 0x3c;
        init[0x20..0x26].copy_from_slice(&[0x00, 0x01, 0x00, 0x02, 0x34, 0x12]);
        init[0x26] = status;
        model.put(&[(MSGQ_OFFSET as usize, init.to_vec())]);
        model
    }

    /// A PMU after INIT, as the harness's `start`: the INIT message is the
    /// queue harness's, and the message tail is then set to `tail`.
    pub fn started(tail: u32, head: u32) -> (Self, Transport) {
        let mut model = Self::queued_init(0);
        let mut transport = Transport::default();
        assert_eq!(transport.receive_init(&mut model), Ok(NvStatus::OK));
        model.trace.clear();
        model.reads.insert(MSGQ_TAIL, vec![tail]);
        model.reads.insert(MSGQ_HEAD, vec![head]);
        transport.interrupt_entry = Some(Gate::running(STATE_INIT_DONE));
        (model, transport)
    }

    pub fn put(&mut self, items: &[(usize, Vec<u8>)]) {
        for (offset, bytes) in items {
            self.surface[*offset..*offset + bytes.len()].copy_from_slice(bytes);
        }
    }

    pub fn register(&self, offset: u32) -> u32 {
        self.reads[&offset][0]
    }

    pub fn joined(&self) -> String {
        self.trace.join(" ")
    }

    fn unmap_or_defer(&mut self, bit: u32, entry: String) -> Result<(), NvStatus> {
        if self.reset_pending {
            self.deferred_unmaps |= 1 << bit;
        } else {
            self.trace.push(entry);
        }
        Ok(())
    }
}

impl Io for Model {
    type Timeout = ();

    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if self.fail_read == Some(offset) {
            self.trace.push(format!("failed-read:{offset:x}"));
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let values = self
            .reads
            .get_mut(&offset)
            .unwrap_or_else(|| panic!("unexpected read {offset:#x}"));
        let value = if values.len() > 1 {
            values.remove(0)
        } else {
            values[0]
        };
        self.trace.push(format!("r:{offset:x}:{value:x}"));
        Ok(value)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.trace.push(format!("w:{offset:x}:{value:x}"));
        if self.fail_write == Some(offset) {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        if [MSGQ_TAIL, LPQ_HEAD, HPQ_HEAD].contains(&offset) {
            self.reads.insert(offset, vec![value]);
        }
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
        let Some(index) = self
            .deliveries
            .iter()
            .position(|delivery| delivery.0 == self.passes)
        else {
            return Ok(false);
        };
        let (_, head, items) = self.deliveries.remove(index);
        self.put(&items);
        self.reads.insert(MSGQ_HEAD, vec![head]);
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
        // One read of 0x10ac08 per registered Falcon the manager passes.
        let reads = match falcon {
            pmu_fbq::FALCON_FECS => 1,
            pmu_fbq::FALCON_GPCCS => 2,
            pmu_fbq::FALCON_SEC2 => 5,
            _ => return Ok(None),
        };
        for _ in 0..reads {
            self.trace.push("r:10ac08:0".to_string());
        }
        Ok(Some(false))
    }

    fn event_time(&mut self) -> Result<u32, NvStatus> {
        self.tick += 0x10;
        self.trace.push(format!("tm:{:x}", self.tick));
        Ok(self.tick)
    }

    fn event(
        &mut self,
        handler: Option<&'static pmu_events::Handler>,
        message: &[u8; 0x40],
    ) -> Result<NvStatus, NvStatus> {
        if let Some(handler) = handler {
            self.trace.push(format!(
                "h:{:06}:{}",
                handler.function,
                hex(&message[4..0x18])
            ));
        }
        Ok(NvStatus(self.handler_status))
    }

    fn state_dump(&mut self, kind: u32) -> Result<(), NvStatus> {
        self.trace.push(format!("dump:{kind:x}"));
        Ok(())
    }

    fn halted(&mut self) -> Result<(), NvStatus> {
        self.trace.push("halt".to_string());
        self.halt_result
    }
}

impl pmu_unload::Io for Model {
    fn memory_system_quiesce(&mut self) -> Result<(), NvStatus> {
        self.trace.push("ms:0".to_string());
        Ok(())
    }

    fn reset_after_failure(&mut self) -> Result<(), NvStatus> {
        self.trace.push("rst".to_string());
        Ok(())
    }

    fn surface_cpu_unmap(&mut self) -> Result<(), NvStatus> {
        self.unmap_or_defer(0, format!("u:{SURFACE:x}:1"))
    }

    fn surface_unmap(&mut self) -> Result<(), NvStatus> {
        self.unmap_or_defer(1, format!("vu:4000000:{SURFACE:x}:0"))
    }

    fn buffer_unmap(&mut self) -> Result<(), NvStatus> {
        self.unmap_or_defer(2, format!("vu:5000000:{BUFFER:x}:0"))
    }
}

pub(crate) fn oracle(kind: &str) -> Vec<Vec<String>> {
    let path = std::env::var("NV_RS_PMU_SERVICE_ORACLE").unwrap();
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|line| line.starts_with(kind))
        .map(|line| line.split('|').map(str::to_string).collect())
        .collect()
}

fn gate(label: &str, state: u32) -> Gate {
    let mut gate = Gate::running(state);
    if let Some((offset, value)) = field(label, "gpu").and_then(|text| text.split_once('=')) {
        let value = number(value);
        match number(offset) {
            0x915 => gate.gpu_915 = value != 0,
            0x917 => gate.gpu_917 = value != 0,
            0x918 => gate.gpu_918 = value as u16,
            0x919 => gate.gpu_918 = (value as u16) << 8,
            0x926 => gate.gpu_926 = value != 0,
            other => panic!("{other:x}"),
        }
    }
    gate
}

#[test]
fn gate_and_marker() {
    let (mut model, mut transport) = Model::started(1, 1);
    let closed = Gate {
        gpu_915: false,
        ..Gate::running(STATE_INIT_DONE)
    };
    assert_eq!(
        service(&mut model, &mut transport, &closed, &mut []),
        Ok(Pass::default())
    );
    assert!(model.trace.is_empty());
    model.reads.insert(MAILBOX0, vec![MAILBOX_MARKER]);
    let pass = service(
        &mut model,
        &mut transport,
        &Gate::running(STATE_INIT_DONE),
        &mut [],
    )
    .unwrap();
    assert!(pass.marker && !pass.raised_again && pass.pending == BIT_MESSAGE);
    // The state word and the transport must agree.
    assert_eq!(
        service(
            &mut model,
            &mut transport,
            &Gate::running(STATE_STARTED),
            &mut []
        ),
        Err(INVALID_STATE)
    );
}

/// Transcript lines 147617-147628: a pass that finds the queue empty.
#[test]
fn empty_pass_equals_transcript_lines_147617_to_147628() {
    let (mut model, mut transport) = Model::started(1, 1);
    model.reads.insert(IRQSTAT, vec![0x40, 0x1]);
    let pass = service(
        &mut model,
        &mut transport,
        &Gate::running(STATE_INIT_DONE),
        &mut [],
    )
    .unwrap();
    assert_eq!(pass.after, 0);
    assert_eq!(
        model.joined(),
        "r:10a008:40 r:10a018:387d r:10a01c:10072 r:10a094:0 r:10a4c8:1 r:10a4cc:1 w:10a004:40 \
         r:10a4c8:1 r:10a4cc:1 r:10a008:1 r:10a018:387d r:10a01c:10072"
    );
}

#[test]
#[ignore = "needs NV_RS_PMU_SERVICE_ORACLE"]
fn compare_original_service_entry() {
    let rows = oracle("S|");
    for row in &rows {
        let label = row[1].as_str();
        let tail = field(label, "tail").map_or(1, number);
        let items = field(label, "msgs").map_or(Vec::new(), writes);
        let (mut model, mut transport) =
            Model::started(tail, (tail + items.len() as u32) % pmu_fbq::ELEMENTS);
        model.put(&items);
        for (key, register) in [
            ("stat", IRQSTAT),
            ("mask", IRQMASK),
            ("dest", IRQDEST),
            ("mailbox", MAILBOX0),
        ] {
            if let Some(text) = field(label, key) {
                model
                    .reads
                    .insert(register, text.split('/').map(number).collect());
            }
        }
        model.handler_status = field(label, "handler").map_or(0, number);
        let state = field(label, "state_word").map_or(STATE_INIT_DONE, number);
        let result = service(&mut model, &mut transport, &gate(label, state), &mut []);
        if row[2] == "loop" || row[2] == "skew" {
            assert!(result.is_err(), "{label}");
            assert!(row[4].starts_with(&model.joined()), "{label}");
            continue;
        }
        assert_eq!(format!("{:x}", result.unwrap().after), row[2], "{label}");
        assert_eq!(model.joined(), row[4], "{label}");
        assert_eq!(
            field(&row[3], "tail").map(number),
            Some(model.register(MSGQ_TAIL)),
            "{label}"
        );
        assert_eq!(
            field(&row[3], "stats"),
            Some(statistics(&transport).as_str())
        );
    }
    assert_eq!(rows.len(), 111);
}

#[test]
#[ignore = "needs NV_RS_PMU_SERVICE_ORACLE"]
fn compare_original_init_through_service() {
    let rows = oracle("I|");
    for row in &rows {
        let label = row[1].as_str();
        let mut model = Model::new(
            number(field(label, "tail").unwrap()),
            number(field(label, "head").unwrap()),
        );
        model.put(&field(label, "msgs").map_or(Vec::new(), writes));
        let mut transport = Transport::default();
        let result = service(
            &mut model,
            &mut transport,
            &Gate::running(STATE_STARTED),
            &mut [],
        );
        assert_eq!(model.joined(), row[4], "{label}");
        match result {
            Ok(pass) => {
                assert_eq!(format!("{:x}", pass.after), row[2], "{label}");
                assert_eq!(pass.init, Some(NvStatus::OK));
            }
            Err(_) => assert_eq!(row[2], "fault", "{label}"),
        }
        assert_eq!(
            field(&row[3], "ready").map(number),
            Some(u32::from(transport.is_ready()))
        );
        assert_eq!(
            field(&row[3], "value").map(number),
            Some(u32::from(transport.falcon_value()))
        );
    }
    assert_eq!(rows.len(), 6);
}

#[test]
#[ignore = "needs NV_RS_PMU_SERVICE_ORACLE"]
fn compare_original_requests_through_service() {
    let mut rows = oracle("P|");
    rows.extend(oracle("R|"));
    let mut world = Model::started(1, 1);
    for row in &rows {
        let label = row[1].as_str();
        if field(label, "fresh") == Some("1") {
            world = Model::started(1, 1);
        }
        let (model, transport) = (&mut world.0, &mut world.1);
        model.trace.clear();
        model.passes = 0;
        model.deliveries = deliveries(field(label, "d"));
        model.checks =
            field(label, "checks").map_or(Vec::new(), |text| text.split(',').map(number).collect());
        let status = if row[0] == "P" {
            let mut request = unhex(field(label, "rpc").unwrap());
            let queue = if field(label, "queue") == Some("0") {
                Queue::High
            } else {
                Queue::Low
            };
            let status = transport.execute_on(model, queue, &mut request).unwrap();
            assert_eq!(field(&row[3], "after"), Some(hex(&request).as_str()));
            status
        } else {
            let falcon = number(field(label, "falcon").unwrap());
            let status = transport.falcon_request(model, falcon, 0, (1, 0)).unwrap();
            assert_eq!(
                field(&row[3], "a37d").map(number),
                Some(u32::from(transport.region_sent()))
            );
            status
        };
        assert_eq!(format!("{:x}", status.0), row[2], "{label}");
        assert_eq!(model.joined(), row[4], "{label}");
        if let Some(tail) = field(&row[3], "tail") {
            assert_eq!(number(tail), model.register(MSGQ_TAIL), "{label}");
            assert_eq!(
                field(&row[3], "stats"),
                Some(statistics(transport).as_str())
            );
        }
    }
    assert_eq!(rows.len(), 39);
}

fn runtime_pass(model: &mut Model, transport: &mut Transport) -> Result<Pass, NvStatus> {
    let gate = transport.interrupt_entry.unwrap();
    let result = service(model, transport, &gate, &mut []);
    assert!(!transport.has_failed());
    assert_eq!(
        crate::gpu::gv100_p0_boost::unconfirmed_rail_margin_uv(false, transport.has_failed()),
        Some(25_000)
    );
    result
}

#[test]
fn mixed_irq_message_failure_keeps_first_error_and_allows_retry() {
    for halt in [Ok(()), Err(NvStatus::NOT_SUPPORTED)] {
        // Out-of-range tail makes receive fail before reading the surface.
        let (mut model, mut transport) = Model::started(pmu_fbq::ELEMENTS, 1);
        model.reads.insert(IRQSTAT, vec![BIT_MESSAGE | BIT_HALT]);
        model.halt_result = halt;
        for _ in 0..2 {
            model.trace.clear();
            assert_eq!(runtime_pass(&mut model, &mut transport), Err(INVALID_STATE));
            assert_eq!(
                model.joined(),
                "r:10a008:50 r:10a018:387d r:10a01c:10072 r:10a094:0 r:10a4c8:1 r:10a4cc:10 halt"
            );
        }
        model.reads.insert(IRQSTAT, vec![BIT_MESSAGE]);
        model.reads.insert(MSGQ_TAIL, vec![1]);
        assert_eq!(
            runtime_pass(&mut model, &mut transport).unwrap().pending,
            BIT_MESSAGE
        );
    }
}

#[test]
fn mixed_irq_external_error_marker_halt_then_ack() {
    let (mut model, mut transport) = Model::started(1, 1);
    model
        .reads
        .insert(IRQSTAT, vec![BIT_EXTERNAL_ERROR | BIT_MESSAGE | BIT_HALT]);
    model.reads.insert(MAILBOX0, vec![MAILBOX_MARKER]);
    for (halt, fail_write, result, suffix) in [
        (
            Err(NvStatus::NOT_SUPPORTED),
            None,
            Err(NvStatus::NOT_SUPPORTED),
            "",
        ),
        (
            Ok(()),
            Some(IRQSCLR),
            Err(NvStatus::INVALID_ARGUMENT),
            " w:10a004:70",
        ),
        (
            Ok(()),
            None,
            Ok(true),
            " w:10a004:70 r:10a008:70 r:10a018:387d r:10a01c:10072",
        ),
    ] {
        model.trace.clear();
        model.halt_result = halt;
        model.fail_write = fail_write;
        assert_eq!(
            runtime_pass(&mut model, &mut transport).map(|pass| pass.marker),
            result
        );
        assert_eq!(model.joined(), format!(
            "r:10a008:70 r:10a018:387d r:10a01c:10072 dump:1 r:10a16c:80000005 w:10a16c:5 r:10a094:feedfeed w:10a094:0 halt{suffix}"
        ));
    }
}

#[test]
fn mixed_irq_faults_before_halt_preserve_the_error() {
    for offset in [EXTERNAL_ERROR, MAILBOX0, MSGQ_HEAD] {
        let (mut model, mut transport) = Model::started(1, 1);
        model
            .reads
            .insert(IRQSTAT, vec![BIT_EXTERNAL_ERROR | BIT_MESSAGE | BIT_HALT]);
        model.fail_read = Some(offset);
        model.halt_result = Err(NvStatus::NOT_SUPPORTED);
        assert_eq!(
            runtime_pass(&mut model, &mut transport),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(model
            .joined()
            .ends_with(&format!("failed-read:{offset:x} halt")));
        assert_eq!(model.trace.iter().filter(|s| *s == "halt").count(), 1);
    }
}

#[test]
fn mixed_irq_invalid_pending_words_never_dispatch() {
    for reg in [IRQSTAT, IRQMASK, IRQDEST] {
        let (mut model, mut transport) = Model::started(1, 1);
        model.fail_read = Some(reg);
        assert_eq!(
            runtime_pass(&mut model, &mut transport),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert!(model.joined().ends_with(&format!("failed-read:{reg:x}")));

        // A fault in the final snapshot must not repeat the callback or ack.
        model.fail_read = None;
        model.trace.clear();
        model.reads.insert(IRQSTAT, vec![BIT_HALT]);
        model.reads.insert(reg, vec![model.register(reg), u32::MAX]);
        assert_eq!(
            runtime_pass(&mut model, &mut transport),
            Err(crate::gpu::stage::GPU_IS_LOST)
        );
        assert_eq!(&model.trace[3..5], &["halt", "w:10a004:10"]);
        assert_eq!(model.trace.len(), 8);

        for bad in [u32::MAX, 0xbad0_0050, 0xbadf_0070] {
            let (mut model, mut transport) = Model::started(1, 1);
            model.reads.insert(IRQSTAT, vec![BIT_MESSAGE | BIT_HALT]);
            model.reads.insert(reg, vec![bad]);
            assert_eq!(
                runtime_pass(&mut model, &mut transport),
                Err(crate::gpu::stage::GPU_IS_LOST)
            );
            assert_eq!(model.trace.len(), 3);
        }
    }
}

#[test]
fn mixed_irq_invalid_dispatch_and_queue_words_fail_closed() {
    for bad in [u32::MAX, 0xbad0_0050, 0xbadf_0070] {
        // EXTERNAL_ERROR fault must not write back a masked fault word or ack IRQSCLR.
        let (mut model, mut transport) = Model::started(1, 1);
        model.reads.insert(IRQSTAT, vec![BIT_EXTERNAL_ERROR]);
        model.reads.insert(EXTERNAL_ERROR, vec![bad]);
        assert_eq!(
            runtime_pass(&mut model, &mut transport),
            Err(crate::gpu::stage::GPU_IS_LOST)
        );
        assert!(
            !model
                .trace
                .iter()
                .any(|s| s.starts_with(&format!("w:{EXTERNAL_ERROR:x}:"))
                    || s.starts_with(&format!("w:{IRQSCLR:x}:"))),
            "trace={:?}",
            model.trace
        );

        // MAILBOX0 fault must not clear the mailbox, dispatch, or ack IRQSCLR.
        let (mut model, mut transport) = Model::started(1, 1);
        model.reads.insert(IRQSTAT, vec![BIT_MESSAGE]);
        model.reads.insert(MAILBOX0, vec![bad]);
        assert_eq!(
            runtime_pass(&mut model, &mut transport),
            Err(crate::gpu::stage::GPU_IS_LOST)
        );
        assert!(
            !model
                .trace
                .iter()
                .any(|s| s.starts_with(&format!("w:{MAILBOX0:x}:"))
                    || s.starts_with(&format!("w:{IRQSCLR:x}:"))),
            "trace={:?}",
            model.trace
        );

        // MSGQ_HEAD / MSGQ_TAIL fault on post-service re-check must not re-raise BIT_MESSAGE.
        for reg in [MSGQ_HEAD, MSGQ_TAIL] {
            let (mut model, mut transport) = Model::started(1, 1);
            model.reads.insert(IRQSTAT, vec![BIT_MESSAGE]);
            model.reads.insert(reg, vec![1, bad]);
            assert_eq!(
                runtime_pass(&mut model, &mut transport),
                Err(crate::gpu::stage::GPU_IS_LOST)
            );
            assert!(
                !model
                    .trace
                    .iter()
                    .any(|s| s.starts_with(&format!("w:{IRQSSET:x}:"))),
                "trace={:?}",
                model.trace
            );
        }
    }
}

#[test]
fn mixed_irq_init_firmware_failure_is_distinct_from_io_failure() {
    for (status, fail_read, expected, failed) in [
        (0, None, Ok(Some(NvStatus::OK)), false),
        (1, None, Err(INVALID_STATE), true),
        (0, Some(MSGQ_TAIL), Err(NvStatus::INVALID_ARGUMENT), false),
    ] {
        let mut model = Model::queued_init(status);
        model.reads.insert(IRQSTAT, vec![BIT_MESSAGE | BIT_HALT]);
        model.fail_read = fail_read;
        let mut transport = Transport::default();
        let result = service(
            &mut model,
            &mut transport,
            &Gate::running(STATE_STARTED),
            &mut [],
        );
        assert_eq!(result.map(|pass| pass.init), expected);
        assert_eq!(transport.has_failed(), failed);
        assert_eq!(transport.is_ready(), expected.is_ok());
        let tail = model.joined();
        if fail_read.is_some() {
            assert!(tail.ends_with("failed-read:10a4cc halt"));
        } else {
            assert!(tail.contains("halt w:10a004:50"));
        }
    }
}

#[test]
fn faulted_msgq_tail_during_init_fails_closed_without_acking_irq() {
    for fault in [u32::MAX, 0xbad0_0001] {
        let mut model = Model::queued_init(0);
        model.reads.insert(IRQSTAT, vec![BIT_MESSAGE]);
        model.reads.insert(MSGQ_TAIL, vec![fault]);
        let mut transport = Transport::default();
        let result = service(
            &mut model,
            &mut transport,
            &Gate::running(STATE_STARTED),
            &mut [],
        );
        assert_eq!(result.map(|pass| pass.init), Err(INVALID_STATE));
        assert!(!transport.is_ready());
        assert!(!transport.has_failed());
        assert!(
            !model
                .trace
                .iter()
                .any(|s| s.starts_with(&format!("w:{IRQSCLR:x}:"))),
            "trace={:?}",
            model.trace
        );
    }
}
