//! Light-secure PMU command and message transport over framebuffer queues.
//!
//! After the light-secure start the PMU and the driver exchange fixed-size
//! elements that live in the surface the driver allocated (framebuffer
//! memory, see `pmu_ls_start`), not in Falcon data memory:
//!
//! | queue | logical | position registers     | elements   | surface offset |
//! |-------|---------|------------------------|------------|----------------|
//! | HPQ   | 0       | head 0x10a800          | 16 x 0x800 | 0x200          |
//! | LPQ   | 1       | head 0x10a804          | 16 x 0x800 | 0x8200         |
//! | MSGQ  | 2       | head 0x10a4c8, tail 0x10a4cc | 16 x 0x40 | 0x10200  |
//!
//! The table gives the GV100 register offsets. NVIDIA's GP107 driver selects command
//! heads 0x10a4a0 and 0x10a4a4 from Falcon queue information populated by
//! _nv052061rm. Both chips use the same surface layout and message registers.
//!
//! Original functions reproduced: the transport's message function
//! _nv052433rm (INIT branch with _nv051847rm and _nv052416rm; reply branch
//! with _nv028644rm and the queue functions _nv013398rm, _nv013399rm,
//! _nv013410rm, _nv013403rm, _nv013384rm), the synchronous request
//! _nv052461rm with the post _nv052441rm, and the light-secure manager's
//! Falcon request _nv043191rm -> _nv016743rm (region command, bootstrap
//! command).  The wait is the polling wait of _nv052635rm: one interrupt
//! service pass per iteration, under the caller's locks.
//!
//! The reader applies the original's checks in the original's order (see
//! `Transport::receive`); a message the original rejects stays in the queue,
//! as it does there.  Event messages are classified and counted as in
//! `pmu_events` and handed to the provider (`Io::event`); a provider that
//! does not implement the two event functions refuses them.  Requests go to
//! either command queue (`execute_on`); with `interrupt_entry` set every
//! wait pass runs the PMU class's interrupt service (`pmu_irq_service`)
//! instead of the message function alone.
//!
//! Not reproduced, and refused when met: a reply for an unknown sequence, a
//! message with unit 0 or with a length the original never gets past (it
//! reads the same element again without end), command memory that is not
//! immediately available, the callback form of a request and anything after
//! a request timed out.  The outer `Err` is a provider failure or one of
//! these refusals; the inner status is what the original returns.
use super::{
    pmu_command_memory::{Allocation, CommandMemory},
    pmu_events, pmu_irq_service,
    pmu_reply::firmware_status,
};
use nv_rs_abi::NvStatus;

pub const HPQ_OFFSET: u32 = 0x200;
pub const LPQ_OFFSET: u32 = 0x8200;
pub const MSGQ_OFFSET: u32 = 0x1_0200;
pub const COMMAND_ELEMENT: u32 = 0x800;
pub const MESSAGE_ELEMENT: u32 = 0x40;
pub const ELEMENTS: u32 = 16;
/// Messages one `Transport::receive` call takes before it refuses.
pub const RECEIVE_LIMIT: u32 = 2 * ELEMENTS;
/// Build identification the INIT handler reads: 0x34 bytes at 0x10610
/// (magic, 16 bytes, two further 16-byte fields).
pub const BUILD_FIELDS: [u32; 2] = [0x1_0624, 0x1_0634];
pub const BUILD_FIELD_BYTES: usize = 0x10;
pub const HPQ_HEAD: u32 = 0x10_a800;
pub const LPQ_HEAD: u32 = 0x10_a804;
/// The **Pascal** command doorbells. Evidence (W56, from the P40 stock trace, 89 508 writes): the vendor
/// driver writes `0x10a4a0` 26 times with a 4-bit counter that wraps at 16 — `1..f,0,1..a` — i.e. the
/// push index of a 16-element queue, and it **never** writes `0x10a800`, which is the GP100-family default
/// this module still uses elsewhere (A111).
pub const PASCAL_HPQ_HEAD: u32 = 0x10_a4a0;
pub const PASCAL_LPQ_HEAD: u32 = 0x10_a4a4;
const GP107_HPQ_HEAD: u32 = PASCAL_HPQ_HEAD;
const GP107_LPQ_HEAD: u32 = PASCAL_LPQ_HEAD;
pub const MSGQ_HEAD: u32 = 0x10_a4c8;
pub const MSGQ_TAIL: u32 = 0x10_a4cc;
pub const INIT_MESSAGE_BYTES: usize = 0x3c;
pub const UNIT_INIT: u8 = 0x0f;
pub const UNIT_ACR: u8 = 0x0a;
/// Units are numbered below this (first byte of the queue information).
pub const UNIT_LIMIT: u8 = 0x22;
pub const MESSAGE_BYTES_LIMIT: u8 = 0x30;
/// Offset of the request inside a command element.
pub const REQUEST_OFFSET: u32 = 0x14;
pub const REQUEST_BYTES_LIMIT: usize = 0x7f0;
pub const SEQUENCES: u8 = 64;
pub const REPLY_CHECK_LINE: u32 = 0x3d7;
/// Preset of the request's status word.
pub const STATUS_PRESET: u8 = 0x1b;

pub const TIMEOUT: NvStatus = NvStatus(0x65);
pub const NOT_READY: NvStatus = NvStatus(0x55);
pub const INVALID_STATE: NvStatus = NvStatus(0x40);
pub const NO_MEMORY: NvStatus = NvStatus(0x1a);
pub const TOO_LARGE: NvStatus = NvStatus(0x3f);
pub const NO_CALLBACK: NvStatus = NvStatus(0x3d);
pub const OUT_OF_RANGE: NvStatus = NvStatus(0x3b);
pub const NOT_SUPPORTED: NvStatus = NvStatus(0x56);
pub const GENERIC: NvStatus = NvStatus(0xffff);

pub const FALCON_PMU: u32 = 0;
pub const FALCON_FECS: u32 = 2;
pub const FALCON_GPCCS: u32 = 3;
pub const FALCON_SEC2: u32 = 7;
pub const ACR_FUNCTION_REGION: u8 = 0;
pub const ACR_FUNCTION_BOOTSTRAP: u8 = 2;
pub const ACR_REQUEST_BYTES: usize = 0x18;

/// The two command queues (the last argument of _nv052461rm).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Queue {
    High,
    Low,
}

impl Queue {
    /// The default GV100 register. A live transport uses its selected layout.
    pub const fn head(self) -> u32 {
        match self {
            Self::High => HPQ_HEAD,
            Self::Low => LPQ_HEAD,
        }
    }

    pub const fn offset(self) -> u32 {
        match self {
            Self::High => HPQ_OFFSET,
            Self::Low => LPQ_OFFSET,
        }
    }
}

pub trait Io {
    type Timeout;
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus>;
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus>;
    /// Copy out of the mapped surface.
    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus>;
    /// Copy into the mapped surface.
    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus>;
    /// Optional diagnostic channel: the kernel provider records a bring-up note, tests and other
    /// providers ignore it. Used to attribute a refusal to one of this module's own checks.
    fn note(&mut self, _code: u32, _value: u32) {}

    /// Copy a command element into the mapped surface: `header`, then
    /// `request`, then zeros up to `COMMAND_ELEMENT` bytes. The original
    /// makes one 0x800-byte copy, and so does this default; a provider that
    /// cannot hold an element on its stack writes the three parts itself.
    fn surface_write_command(
        &mut self,
        offset: u32,
        header: &[u8; REQUEST_OFFSET as usize],
        request: &[u8],
    ) -> Result<(), NvStatus> {
        let mut element = [0u8; COMMAND_ELEMENT as usize];
        let end = header.len() + request.len();
        element[..header.len()].copy_from_slice(header);
        element
            .get_mut(header.len()..end)
            .ok_or(INVALID_STATE)?
            .copy_from_slice(request);
        self.surface_write(offset, &element)
    }
    /// KernelBus+4a8 with argument 3 after a command element was written.
    fn bus_flush(&mut self) -> Result<(), NvStatus>;
    fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus>;
    fn timeout_check(
        &mut self,
        timeout: &mut Self::Timeout,
        line: u32,
    ) -> Result<NvStatus, NvStatus>;
    /// One interrupt service pass; true when the PMU message interrupt was
    /// pending (the caller then runs the message function).
    fn interrupt_pass(&mut self) -> Result<bool, NvStatus>;
    /// _nv053004rm(…, 0x2d) and the client notifications after INIT.
    fn init_done(&mut self) -> Result<(), NvStatus>;
    fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus>;
    /// The light-secure manager's Falcon lookup (_nv043198rm): `None` when the
    /// Falcon is unknown, else its byte +3ac.
    fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus>;
    /// The timer value _nv052459rm reads for an event (_nv059599rm).
    fn event_time(&mut self) -> Result<u32, NvStatus> {
        Err(NOT_SUPPORTED)
    }
    /// The function _nv052457rm selects for an event (`None`: the original
    /// records a diagnostic and drops the message).  The status is reported,
    /// not acted on.
    fn event(
        &mut self,
        _handler: Option<&'static pmu_events::Handler>,
        _message: &[u8; MESSAGE_ELEMENT as usize],
    ) -> Result<NvStatus, NvStatus> {
        Err(NOT_SUPPORTED)
    }
    /// The class's state dump (vtable +508) of the interrupt service.
    fn state_dump(&mut self, _kind: u32) -> Result<(), NvStatus> {
        Err(NOT_SUPPORTED)
    }
    /// The halt interrupt's function PMU+2a0 (_nv052476rm), not reproduced.
    fn halted(&mut self) -> Result<(), NvStatus> {
        Err(NOT_SUPPORTED)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InitMessage {
    /// Command memory the PMU hands out: offset and bytes (message +0x20, +0x22).
    pub memory_offset: u16,
    pub memory_bytes: u16,
    /// Stored at Falcon+5d0 (message +0x24).
    pub falcon_value: u16,
    /// Firmware status (message +0x26).
    pub status: u8,
}

impl InitMessage {
    /// The checks of _nv052433rm on the first message: unit 0x0f, type 0.
    pub fn parse(bytes: &[u8; INIT_MESSAGE_BYTES]) -> Option<Self> {
        if bytes[0] != UNIT_INIT || bytes[6] != 0 {
            return None;
        }
        Some(Self {
            memory_offset: u16::from_le_bytes([bytes[0x20], bytes[0x21]]),
            memory_bytes: u16::from_le_bytes([bytes[0x22], bytes[0x23]]),
            falcon_value: u16::from_le_bytes([bytes[0x24], bytes[0x25]]),
            status: bytes[0x26],
        })
    }
}

/// A reply message element as the original's queue reader interprets it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MessageElement {
    pub unit: u8,
    pub bytes: u8,
    /// 16-bit length at +0xa, message number at +0xc.
    pub length: u16,
    pub number: u16,
    /// The 16-bit words of the first (length + 7) & !3 bytes sum to zero.
    pub checksum_ok: bool,
    pub is_reply: bool,
    pub sequence: u8,
    pub flags: u8,
}

impl MessageElement {
    pub fn parse(element: &[u8; MESSAGE_ELEMENT as usize]) -> Self {
        let length = u16::from_le_bytes([element[0xa], element[0xb]]);
        let covered = ((usize::from(length) + 7) & !3).min(element.len());
        let sum = element[..covered]
            .as_chunks::<2>()
            .0
            .iter()
            .fold(0u16, |sum, word| {
                sum.wrapping_add(u16::from_le_bytes(*word))
            });
        let class = u32::from_le_bytes([element[4], element[5], element[6], element[7]]);
        Self {
            unit: element[0],
            bytes: element[1],
            length,
            number: u16::from_le_bytes([element[0xc], element[0xd]]),
            checksum_ok: sum == 0,
            is_reply: class & 0x00ff_ff00 == 0x0004_0f00,
            sequence: element[0x14],
            flags: element[0x15],
        }
    }
}

/// The first 0x14 bytes of the command element the original builds for a
/// request, and the bytes it takes from the PMU's command memory.
pub fn command_header(
    index: u32,
    heap_offset: u16,
    sequence: u8,
    request: &[u8],
) -> Option<([u8; REQUEST_OFFSET as usize], u16)> {
    command_header_with_scratch(index, heap_offset, sequence, request, 0)
}

/// Same as `command_header`, adding `scratch_bytes` (`_nv052441rm` `param_5`) to
/// the DMEM heap allocation size `(request.len() + scratch_bytes + 0x17) & !3`.
pub fn command_header_with_scratch(
    index: u32,
    heap_offset: u16,
    sequence: u8,
    request: &[u8],
    scratch_bytes: usize,
) -> Option<([u8; REQUEST_OFFSET as usize], u16)> {
    let heap_bytes = (request.len().checked_add(scratch_bytes)? + 0x17) & !3;
    if request.len() < 4 || heap_bytes >= COMMAND_ELEMENT as usize {
        return None;
    }
    let mut element = [0u8; REQUEST_OFFSET as usize];
    element[..4].copy_from_slice(&index.to_le_bytes());
    element[4..6].copy_from_slice(&(heap_bytes as u16).to_le_bytes());
    element[6..8].copy_from_slice(&heap_offset.to_le_bytes());
    // The 12-byte command: unit, size, control flags, sequence; flags byte of
    // the request; the request's address in command memory.
    element[8] = request[1];
    element[9] = 0x0c;
    element[0xa] = 1;
    element[0xb] = sequence;
    element[0xd] = request[0];
    element[0x10..0x14].copy_from_slice(&(u32::from(heap_offset) + REQUEST_OFFSET).to_le_bytes());
    Some((element, heap_bytes as u16))
}

/// Size of the self-contained run-script element (`_nv016035rm` memsets 0x724 and submits 0x720).
pub const RUN_SCRIPT_ELEMENT: usize = 0x720;
/// Where `_nv016035rm` copies the script into the element (`memcpy(element + 0x18, …)`).
pub const RUN_SCRIPT_OFFSET: usize = 0x18;
/// Length fields `_nv016035rm` writes at the element's tail: words, then bytes.
pub const RUN_SCRIPT_WORDS: usize = 0x718;
pub const RUN_SCRIPT_BYTES: usize = 0x71c;

/// Builds the run-script element exactly as `_nv016035rm` does (REA, JOURNAL W26):
///
/// * `element[0]` = queue element index, `element[1] = 0x02`, `element[2] = 0x01`
/// * the script words are copied **into the element** at [`RUN_SCRIPT_OFFSET`]
/// * `u32` script length in words at [`RUN_SCRIPT_WORDS`], in bytes at [`RUN_SCRIPT_BYTES`]
/// * the reply/OUT area is the element's own tail (submit length [`RUN_SCRIPT_ELEMENT`])
///
/// The P40 does not take the script through the surface offset and a pointer; that was our
/// mistake for many windows. `None` when the script does not fit, matching the original's
/// `(len + 3 & ~3) + len * 4 <= 0x700` bound.
pub fn run_script_element(index: u8, script: &[u32], out: &mut [u8]) -> Option<usize> {
    let words = script.len();
    let bytes = words.checked_mul(4)?;
    let end = RUN_SCRIPT_OFFSET.checked_add(bytes)?;
    if out.len() < RUN_SCRIPT_ELEMENT || end > RUN_SCRIPT_WORDS {
        return None;
    }
    // The original's bound: the length prefix and the script's OUT area must fit before 0x700.
    if ((bytes + 3) & !3) + bytes > 0x700 {
        return None;
    }
    out[..RUN_SCRIPT_ELEMENT].fill(0);
    out[0] = index;
    out[1] = 0x02;
    out[2] = 0x01;
    out[4..8].copy_from_slice(&(RUN_SCRIPT_ELEMENT as u32).to_le_bytes());
    let mut i = 0;
    while i < words {
        let w = script[i].to_le_bytes();
        let at = RUN_SCRIPT_OFFSET + i * 4;
        out[at] = w[0];
        out[at + 1] = w[1];
        out[at + 2] = w[2];
        out[at + 3] = w[3];
        i += 1;
    }
    let w = (words as u32).to_le_bytes();
    out[RUN_SCRIPT_WORDS..RUN_SCRIPT_WORDS + 4].copy_from_slice(&w);
    let b = (bytes as u32).to_le_bytes();
    out[RUN_SCRIPT_BYTES..RUN_SCRIPT_BYTES + 4].copy_from_slice(&b);
    Some(RUN_SCRIPT_ELEMENT)
}

/// The command element the original builds for a request: the header, the
/// request and zeros.
pub fn command_element(
    index: u32,
    heap_offset: u16,
    sequence: u8,
    request: &[u8],
) -> Option<([u8; COMMAND_ELEMENT as usize], u16)> {
    let (header, heap_bytes) = command_header(index, heap_offset, sequence, request)?;
    let mut element = [0u8; COMMAND_ELEMENT as usize];
    element[..REQUEST_OFFSET as usize].copy_from_slice(&header);
    element[REQUEST_OFFSET as usize..REQUEST_OFFSET as usize + request.len()]
        .copy_from_slice(request);
    Some((element, heap_bytes))
}

/// The region request (function 0) of the ACR unit.
pub fn region_request(region: u32, offset: u32) -> [u8; ACR_REQUEST_BYTES] {
    let mut request = [0u8; ACR_REQUEST_BYTES];
    request[1] = UNIT_ACR;
    request[2] = ACR_FUNCTION_REGION;
    request[0x10..0x14].copy_from_slice(&region.to_le_bytes());
    request[0x14..0x18].copy_from_slice(&offset.to_le_bytes());
    request
}

/// The bootstrap request (function 2) of the ACR unit.
pub fn bootstrap_request(falcon: u32, reset: bool) -> [u8; ACR_REQUEST_BYTES] {
    let mut request = [0u8; ACR_REQUEST_BYTES];
    request[1] = UNIT_ACR;
    request[2] = ACR_FUNCTION_BOOTSTRAP;
    request[0x10..0x14].copy_from_slice(&falcon.to_le_bytes());
    request[0x14] = u8::from(reset);
    request
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Pending {
    queue: Queue,
    sequence: u8,
    index: u32,
    heap_offset: u16,
    bytes: usize,
    done: bool,
}

/// W128: record the first 24 bytes of a message element (diagnostics).
fn note_message<S: Io>(io: &mut S, element: &[u8]) {
    let word = |o: usize| u32::from_le_bytes([element[o], element[o + 1], element[o + 2], element[o + 3]]);
    let mut i = 0usize;
    while i < 6 {
        io.note(0x4c47_11b0 + i as u32, word(i * 4));
        i += 1;
    }
}

pub struct Transport {
    command_heads: [u32; 2],
    memory: Option<CommandMemory>,
    ready: bool,
    failed: bool,
    falcon_value: u16,
    last_sequence: u8,
    next_number: u16,
    /// Messages whose number or checksum the original would report.
    pub irregular_messages: u32,
    pending: Option<Pending>,
    /// The region command was accepted (OBJACR+37d).
    region_sent: bool,
    pub build: [[u8; BUILD_FIELD_BYTES]; 2],
    /// The original's message buffer (transport +1a8).  A message shorter
    /// than the previous one leaves the previous bytes behind it, and the
    /// original classifies it by them.
    message: [u8; MESSAGE_ELEMENT as usize],
    pub statistics: pmu_events::Statistics,
    /// Messages the original's reader rejected and left in the queue.
    pub rejected_messages: u32,
    /// PMU+f70: set by the unload's detach command, cleared by its event.
    pub detach_pending: bool,
    /// When set, a wait pass that sees the PMU interrupt runs the class's
    /// interrupt service with this gate.
    pub interrupt_entry: Option<pmu_irq_service::Gate>,
    /// W128: offset of the last command element in the surface (diagnostics).
    pub last_element_offset: u32,
}

impl Default for Transport {
    fn default() -> Self {
        Self::with_command_heads([HPQ_HEAD, LPQ_HEAD])
    }
}

impl Transport {
    /// NVIDIA's GP107 framebuffer queues use the Pascal command doorbells.
    pub fn for_gp107() -> Self {
        Self::with_command_heads([GP107_HPQ_HEAD, GP107_LPQ_HEAD])
    }

    fn with_command_heads(command_heads: [u32; 2]) -> Self {
        Self {
            command_heads,
            memory: None,
            ready: false,
            failed: false,
            falcon_value: 0,
            last_sequence: 0,
            next_number: 1,
            irregular_messages: 0,
            pending: None,
            region_sent: false,
            build: [[0; BUILD_FIELD_BYTES]; 2],
            message: [0; MESSAGE_ELEMENT as usize],
            statistics: pmu_events::Statistics::default(),
            rejected_messages: 0,
            detach_pending: false,
            interrupt_entry: None,
            last_element_offset: 0,
        }
    }

    pub fn command_head(&self, queue: Queue) -> u32 {
        match queue {
            Queue::High => self.command_heads[0],
            Queue::Low => self.command_heads[1],
        }
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn falcon_value(&self) -> u16 {
        self.falcon_value
    }

    pub fn region_sent(&self) -> bool {
        self.region_sent
    }

    pub fn has_failed(&self) -> bool {
        self.failed
    }

    /// The transport's teardown at unload (_nv052443rm with the kernel-side
    /// object's _nv051831rm): nothing is ready or pending afterwards.
    pub fn shut_down(&mut self) {
        self.ready = false;
        self.pending = None;
        self.memory = None;
        self.region_sent = false;
    }

    /// The first message: _nv052433rm with the PMU not yet initialised.
    pub fn receive_init<S: Io>(&mut self, io: &mut S) -> Result<NvStatus, NvStatus> {
        if self.ready || self.failed {
            return Err(INVALID_STATE);
        }
        let tail = io.read32(MSGQ_TAIL)?;
        if tail != 0 {
            return Ok(INVALID_STATE);
        }
        let mut bytes = [0u8; INIT_MESSAGE_BYTES];
        io.surface_read(MSGQ_OFFSET, &mut bytes)?;
        self.message[..INIT_MESSAGE_BYTES].copy_from_slice(&bytes);
        let Some(message) = InitMessage::parse(&bytes) else {
            return Ok(INVALID_STATE);
        };
        io.write32(MSGQ_TAIL, tail + 1)?;
        let status = firmware_status(message.status);
        if status != NvStatus::OK {
            self.failed = true;
            return Ok(status);
        }
        for (field, offset) in self.build.iter_mut().zip(BUILD_FIELDS) {
            io.surface_read(offset, field)?;
        }
        self.memory = CommandMemory::new(
            u32::from(message.memory_offset),
            u32::from(message.memory_bytes),
        )
        .ok();
        self.falcon_value = message.falcon_value;
        self.ready = true;
        io.init_done()?;
        Ok(NvStatus::OK)
    }

    /// The message loop of _nv052433rm: every message present.
    ///
    /// Per message, in the original's order (_nv028644rm, _nv013410rm,
    /// _nv013403rm, _nv013384rm): head and tail (equal: done); tail again;
    /// head; the 0x40-byte element.  The 16-bit number at +0xc and the
    /// 16-bit sum are compared and only reported.  Then:
    ///
    /// * length (+0xa) + 4 >= 0x40: rejected;
    /// * unit (byte 0) at or above 0x22: rejected;
    /// * size (byte 1) above 0x30: rejected;
    /// * size below 5: only the four header bytes are taken;
    /// * otherwise head is read once more and bytes 4..size are taken.
    ///
    /// A rejected message ends the loop with the tail written back
    /// unchanged, so it stays in the queue (`rejected_messages`).  An
    /// accepted one advances the tail only when length + 4 does not exceed
    /// the bytes taken; the original would read any other element again
    /// without end, and so it would for unit 0, which it takes for a rewind
    /// mark.  A zero length with a size above 4 makes it take the body from
    /// the next element.  These three are refused here, after accesses the
    /// original also makes.
    ///
    /// Replacement-only bound: the original's loop has none. One call takes at
    /// most `RECEIVE_LIMIT` messages (twice the queue) and then refuses with
    /// `INVALID_STATE`, after the same accesses the original made for them, so
    /// a PMU that posts as fast as the reader consumes cannot hold the caller
    /// here; every caller checks its own deadline between calls.
    pub fn receive<S: Io>(&mut self, io: &mut S, reply: &mut [u8]) -> Result<(), NvStatus> {
        let mut taken_messages = 0u32;
        loop {
            let head = io.read32(MSGQ_HEAD)?;
            let tail = io.read32(MSGQ_TAIL)?;
            if head == tail {
                return Ok(());
            }
            if taken_messages >= RECEIVE_LIMIT {
                // 4c470221/0222/0223: the queue never drained — head, tail, messages taken.
                io.note(0x4c47_02c9, head);
                io.note(0x4c47_02ca, tail);
                io.note(0x4c47_02cb, taken_messages);
                return Err(INVALID_STATE);
            }
            taken_messages += 1;
            let position = io.read32(MSGQ_TAIL)?;
            if position >= ELEMENTS {
                io.note(0x4c47_02cc, position);
                return Err(INVALID_STATE);
            }
            io.read32(MSGQ_HEAD)?;
            let mut element = [0u8; MESSAGE_ELEMENT as usize];
            io.surface_read(MSGQ_OFFSET + position * MESSAGE_ELEMENT, &mut element)?;
            let message = MessageElement::parse(&element);
            if message.number != self.next_number || !message.checksum_ok {
                self.irregular_messages += 1;
            }
            self.next_number = message.number.wrapping_add(1);
            let rejected = u32::from(message.length) + 4 >= MESSAGE_ELEMENT
                || message.unit >= UNIT_LIMIT
                || (message.unit != 0 && message.bytes > MESSAGE_BYTES_LIMIT);
            if rejected {
                io.write32(MSGQ_TAIL, position)?;
                self.rejected_messages += 1;
                return Ok(());
            }
            if message.unit == 0 {
                note_message(io, &element);
                return Err(NOT_SUPPORTED);
            }
            let taken = usize::from(message.bytes).max(4);
            if message.length == 0 && taken > 4 {
                // The original is done with the element after the header
                // and takes the body from the element that follows.
                note_message(io, &element);
                return Err(NOT_SUPPORTED);
            }
            if taken > 4 {
                io.read32(MSGQ_HEAD)?;
            }
            // Byte by byte through opaque values: the kernel module cannot
            // call the compiler's copy routine.
            for (kept, byte) in self.message[..taken].iter_mut().zip(&element[..taken]) {
                *kept = core::hint::black_box(*byte);
            }
            if usize::from(message.length) + 4 > taken {
                io.write32(MSGQ_TAIL, position)?;
                note_message(io, &element);
                return Err(NOT_SUPPORTED);
            }
            io.write32(MSGQ_TAIL, (position + 1) % ELEMENTS)?;
            if !pmu_events::is_reply(&self.message) {
                let now = io.event_time()?;
                self.statistics.record(now, &self.message);
                let key = (self.message[5], self.message[6]);
                if key == pmu_events::DETACHED {
                    self.detach_pending = false;
                }
                io.event(pmu_events::handler(key.0, key.1), &self.message)?;
                continue;
            }
            let (sequence, flags) = (self.message[0x14], self.message[0x15]);
            let pending = match self.pending {
                Some(pending) if sequence == pending.sequence && !pending.done => pending,
                _ => {
                    let pend = self.pending.map_or(0xffff_ffff, |p2| u32::from(p2.sequence) | (u32::from(p2.done) << 8));
                    io.note(0x4c47_11b6, pend | (u32::from(sequence) << 16));
                    note_message(io, &element);
                    return Err(NOT_SUPPORTED);
                }
            };
            // With flags bit 1 the original copies 0x10 bytes into a buffer
            // of its own: the caller's request keeps what was posted.
            let source = pending.queue.offset() + pending.index * COMMAND_ELEMENT + REQUEST_OFFSET;
            if flags & 2 != 0 {
                let mut short = [0u8; 0x10];
                io.surface_read(source, &mut short)?;
            } else {
                // A caller's buffer shorter than the pending request is a
                // refusal, never an index past its end.
                let target = reply.get_mut(..pending.bytes).ok_or(INVALID_STATE)?;
                io.surface_read(source, target)?;
            }
            io.read32(self.command_head(pending.queue))?;
            if let Some(memory) = self.memory.as_mut() {
                memory
                    .release(u32::from(pending.heap_offset))
                    .map_err(|_| INVALID_STATE)?;
            }
            self.pending = Some(Pending {
                done: true,
                ..pending
            });
        }
    }

    /// What a wait pass runs when the PMU interrupt was pending.
    fn pass<S: Io>(&mut self, io: &mut S, reply: &mut [u8]) -> Result<(), NvStatus> {
        // 4c4702d0 = (kernel_state << 16) | (ready << 1) | failed. service() refuses with
        // INVALID_STATE on exactly these inputs, so the note names the branch it would take.
        let state = match self.interrupt_entry {
            Some(gate) => gate.kernel_state,
            None => 0xffff,
        };
        io.note(
            0x4c47_02d0,
            (state << 16) | (u32::from(self.ready) << 1) | u32::from(self.failed),
        );
        // The interrupt-service path deliberately refuses when the gate has not been promoted to
        // INIT_DONE (pmu_irq_service::service, "the state word and the transport must agree"). The
        // per-board Pascal path completes its session init without the bring-up handshake that does
        // the promoting, so the gate stays STARTED while the transport is ready - and every reply
        // was then discarded as INVALID_STATE (0x40) before the message queue was read. The queue
        // itself only needs a ready transport, so take that path instead of weakening the invariant.
        match self.interrupt_entry {
            Some(gate)
                if gate.kernel_state == pmu_irq_service::STATE_INIT_DONE && self.ready =>
            {
                pmu_irq_service::service(io, self, &gate, reply).map(|_| ())
            }
            _ => self.receive(io, reply),
        }
    }

    /// Polling wait of _nv052635rm for a condition on the transport: one
    /// interrupt service pass per iteration, one more after expiry.
    pub fn wait<S: Io>(
        &mut self,
        io: &mut S,
        line: u32,
        scratch: &mut [u8],
        done: fn(&Self) -> bool,
    ) -> Result<NvStatus, NvStatus> {
        if done(self) {
            return Ok(NvStatus::OK);
        }
        let mut timeout = io.timeout_start()?;
        loop {
            if io.interrupt_pass()? {
                self.pass(io, scratch)?;
            }
            if done(self) {
                return Ok(NvStatus::OK);
            }
            let status = io.timeout_check(&mut timeout, line)?;
            if status == TIMEOUT {
                if io.interrupt_pass()? {
                    self.pass(io, scratch)?;
                }
                return Ok(if done(self) { NvStatus::OK } else { TIMEOUT });
            }
            if status != NvStatus::OK {
                return Err(NOT_SUPPORTED);
            }
        }
    }

    /// _nv052461rm: one synchronous request on the low-priority queue.  The
    /// reply overwrites `request`.
    pub fn execute<S: Io>(&mut self, io: &mut S, request: &mut [u8]) -> Result<NvStatus, NvStatus> {
        self.execute_on(io, Queue::Low, request)
    }

    /// _nv052461rm with its queue argument.
    /// Submits the self-contained run-script element (`_nv016035rm`, JOURNAL W26/W27) and waits
    /// for its reply.
    ///
    /// The element is 0x720 bytes, so it is staged in pieces (header, script words, length fields)
    /// instead of being held on the stack: the codegen gate bounds a function's stack to 1 KiB.
    /// Everything else — sequence, head advance, pending record, reply wait — follows
    /// `execute_with_scratch`, so the transport's invariants are unchanged.
    pub fn execute_run_script<S: Io>(
        &mut self,
        io: &mut S,
        queue: Queue,
        script: &[u8],
        heap: u32,
        reply: &mut [u8],
    ) -> Result<NvStatus, NvStatus> {
        if self.failed {
            io.note(0x4c47_02c0, 1);
            return Err(INVALID_STATE);
        }
        if !self.ready {
            io.note(0x4c47_02c0, 2);
            return Ok(NOT_READY);
        }
        if reply.len() < 0x10 {
            io.note(0x4c47_02c0, 3);
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let bytes = script.len();
        if bytes == 0 || bytes % 4 != 0 || RUN_SCRIPT_OFFSET + bytes > RUN_SCRIPT_WORDS {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        if ((bytes + 3) & !3) + bytes > 0x700 {
            return Ok(TOO_LARGE);
        }
        let mut timeout = io.timeout_start()?;
        // W51: the vendor's completion predicate is 0x10a050 == 0x10a054 (drained push/pull pair). It can
        // only mean "our command finished" if it was *unequal* before we published - otherwise it is
        // vacuous. 02e1 = 1 when the pair was already equal at submit; 02e2/02e3 are its two halves.
        let pre_low = io.read32(0x0010_a050).unwrap_or(0xffff_ffff);
        let pre_high = io.read32(0x0010_a054).unwrap_or(0xffff_ffff);
        io.note(0x4c47_02e1, u32::from(pre_low == pre_high));
        io.note(0x4c47_02e2, pre_low);
        io.note(0x4c47_02e3, pre_high);
        let sequence = (self.last_sequence + 1) % SEQUENCES;
        let head = self.command_head(queue);
        let index = io.read32(head)?;
        io.read32(head)?;
        io.read32(head)?;
        if index >= ELEMENTS {
            io.note(0x4c47_02c1, index);
            return Err(INVALID_STATE);
        }
        io.note(0x4c47_02c1, index);
        let slot = queue.offset() + index * COMMAND_ELEMENT;
        let mut header = [0u8; RUN_SCRIPT_OFFSET];
        header[0] = index as u8;
        header[1] = 0x02;
        header[2] = 0x01;
        // The queue dispatcher gates on the u16 at bytes 4-5 (`ld b16 $r11 D[$r3+0x4];
        // size - 8 <= 0x7f8`, firmware file 0x5df1, W102c): left at 0, `0 - 8 = 0xfff8`
        // fails the check and the falcon exits at 0x5cfb — W77's traced value. The original
        // submits 0x720 (REA `_nv016035rm` a45c00, W26) via its pusher (W103a: the
        // constructor itself leaves bytes 4-7 zero - the field is heap-handle semantics, not
        // element size: the next function, file 0x5ee5, validates `D[P+8] == P + 0xc` for the
        // u32 `P` stored here; h4rm0n1c's refusal (1), #1186 #issuecomment-7971187344).
        // `heap` = 0 keeps the submit-size; mclk_heap_handle (W106) overrides it with a P
        // that matches a firmware-built node (0x2e9c/0x2eb0, W105 dumps).
        header[4..8].copy_from_slice(&heap.to_le_bytes());
        if let Err(error) = io.surface_write(slot, &header) {
            io.note(0x4c47_02c4, error.0);
            return Err(error);
        }
        // Straight from the caller's slice: no intermediate buffer, so no memcpy/memset and no
        // stack growth (the codegen gate bounds both).
        let mut done = 0usize;
        while done < bytes {
            let n = core::cmp::min(256, bytes - done);
            if let Err(error) =
                io.surface_write(slot + RUN_SCRIPT_OFFSET as u32 + done as u32, &script[done..done + n])
            {
                io.note(0x4c47_02c5, error.0);
                return Err(error);
            }
            done += n;
        }
        let words = ((bytes / 4) as u32).to_le_bytes();
        let nbytes = (bytes as u32).to_le_bytes();
        if let Err(error) = io.surface_write(slot + RUN_SCRIPT_WORDS as u32, &words) {
            io.note(0x4c47_02c6, error.0);
            return Err(error);
        }
        if let Err(error) = io.surface_write(slot + RUN_SCRIPT_BYTES as u32, &nbytes) {
            io.note(0x4c47_02c6, error.0);
            return Err(error);
        }
        if let Err(error) = io.bus_flush() {
            io.note(0x4c47_02c7, error.0);
            return Err(error);
        }
        self.last_sequence = sequence;
        if let Err(error) = io.write32(head, (index + 1) % ELEMENTS) {
            io.note(0x4c47_02c8, error.0);
            self.failed = true;
            return Err(error);
        }
        self.pending = Some(Pending {
            queue,
            sequence,
            index,
            heap_offset: 0,
            bytes: reply.len(),
            done: false,
        });
        let waited = self.wait_reply(io, reply, &mut timeout, Some((pre_low, pre_high)));
        let retired = self.pending.take().is_some_and(|pending| pending.done);
        // Noted *before* propagating (A74): on Err this is the only record of the wait outcome.
        io.note(
            0x4c47_02c2,
            match &waited {
                Ok(status) => status.0,
                Err(error) => error.0,
            },
        );
        io.note(0x4c47_02cd, u32::from(retired));
        let status = waited.inspect_err(|_| self.failed |= !retired)?;
        // 4c47021a: the wait's own outcome (0 = retired, else the status/timeout code).
        io.note(0x4c47_02c2, if retired { 0 } else { status.0 });
        if status != NvStatus::OK {
            self.failed = true;
            return Ok(status);
        }
        // 4c47021b: the reply byte the status is decoded from, so "the PMU said" is checkable.
        io.note(0x4c47_02c3, u32::from(reply[5]));
        Ok(firmware_status(reply[5]))
    }

    /// W127: largest contiguous free heap space (for diagnostics).
    pub fn last_element_offset(&self) -> u32 {
        self.last_element_offset
    }

    /// W130: consume queued MSGQ entries when no command is pending (diagnostic drain).
    /// Reply messages that do not match a pending entry are dropped by `receive` (it
    /// advances the tail) and reported as Err(NOT_SUPPORTED); loop until the queue is empty.
    pub fn drain_messages<S: Io>(&mut self, io: &mut S) -> u32 {
        let mut removed = 0u32;
        let mut buf = [0u8; 0x40];
        while removed < 32 {
            match self.receive(io, &mut buf) {
                Ok(()) => break,
                Err(_) => removed += 1,
            }
        }
        removed
    }

    pub fn heap_free_bytes(&self) -> u32 {
        self.memory.as_ref().map_or(0, |m| m.largest_free_bytes())
    }

    pub fn execute_on<S: Io>(
        &mut self,
        io: &mut S,
        queue: Queue,
        request: &mut [u8],
    ) -> Result<NvStatus, NvStatus> {
        self.execute_with_scratch(io, queue, request, 0)
    }

    /// _nv052461rm with explicit DMEM `scratch_bytes` (`param_5`, required by
    /// `BOARDOBJ_GRP_CMD` `_nv012207rm`).
    pub fn execute_with_scratch<S: Io>(
        &mut self,
        io: &mut S,
        queue: Queue,
        request: &mut [u8],
        scratch_bytes: usize,
    ) -> Result<NvStatus, NvStatus> {
        if self.failed {
            return Err(INVALID_STATE);
        }
        if request.len() < 0x10 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        if !self.ready {
            return Ok(NOT_READY);
        }
        if request.len() > REQUEST_BYTES_LIMIT {
            return Ok(TOO_LARGE);
        }
        request[0xc..0x10].fill(0);
        request[4] = STATUS_PRESET;
        // W109: stock 580 sends the P40 SEQ request with byte 0 = 0x01 [T] (W102c capture; the
        // vendor's own stock-shaped commands - the three we decoded from mmiotrace). The old
        // short-circuit refused to submit that byte at all (W83a); submit and publish as normal,
        // then return Ok without the MSGQ wait - the no-callback form answers into the script
        // surface (progress words at SEQ_SURFACE_OFFSET + 0x728), which the kernel-side caller
        // polls. The wait's absence must not mark the transport failed.
        let fire_and_forget = request[0] & 3 == 1;
        match request[0] & 3 {
            0 => {}
            1 => {}
            _ => return Err(NOT_SUPPORTED),
        }
        let mut timeout = io.timeout_start()?;
        let sequence = (self.last_sequence + 1) % SEQUENCES;
        let heap_bytes = (request.len().saturating_add(scratch_bytes) + 0x17) & !3;
        if heap_bytes >= COMMAND_ELEMENT as usize {
            return Ok(NO_MEMORY);
        }
        let head = self.command_head(queue);
        let index = io.read32(head)?;
        io.read32(head)?;
        io.read32(head)?;
        if index >= ELEMENTS {
            return Err(INVALID_STATE);
        }
        let memory = match self.memory.as_mut() {
            Some(memory) => memory,
            None => {
                // W115b: attribution - NOT_SUPPORTED with memory: None means the transport
                // lost its heap; an Allocation failure means the heap refused THIS size.
                io.note(0x4c47_08f0, 1);
                return Err(NOT_SUPPORTED);
            }
        };
        let heap_offset = match memory.allocate(heap_bytes as u16) {
            Allocation::Allocated { offset } => u16::try_from(offset).map_err(|_| INVALID_STATE)?,
            other => {
                io.note(0x4c47_08f0, 2 | (heap_bytes as u32) << 16);
                let _ = other;
                return Err(NOT_SUPPORTED);
            }
        };
        self.last_element_offset = queue.offset() + index * COMMAND_ELEMENT;
        let staged =
            command_header_with_scratch(index, heap_offset, sequence, request, scratch_bytes)
                .ok_or(INVALID_STATE)
                .and_then(|(header, _)| {
                    io.surface_write_command(
                        queue.offset() + index * COMMAND_ELEMENT,
                        &header,
                        request,
                    )?;
                    io.bus_flush()
                });
        if let Err(error) = staged {
            // The queue head still names the same slot. Firmware cannot
            // consume a request that has not been published.
            memory
                .release(u32::from(heap_offset))
                .map_err(|_| INVALID_STATE)?;
            return Err(error);
        }
        self.last_sequence = sequence;
        if let Err(error) = io.write32(head, (index + 1) % ELEMENTS) {
            // The write may have reached the GPU despite the error.
            self.failed = true;
            return Err(error);
        }
        if fire_and_forget {
            // PUBLISHED (head advanced); no Pending, no MSGQ wait (no one will answer on this
            // form). The heap allocation stays retained - releasing while firmware may still DMA
            // the copy would be unsound; release-on-report is a follow-up question.
            io.note(0x4c47_02fa, 1);
            return Ok(NvStatus(0));
        }
        self.pending = Some(Pending {
            queue,
            sequence,
            index,
            heap_offset,
            bytes: request.len(),
            done: false,
        });
        // The pending record ends with this call on every exit: a provider
        // failure inside the wait must not leave it for a later caller's
        // shorter buffer.
        let waited = self.wait_reply(io, request, &mut timeout, None);
        let retired = self.pending.take().is_some_and(|pending| pending.done);
        io.note(0x4c47_02c2, match &waited { Ok(s) => s.0, Err(e) => e.0 });
        io.note(0x4c47_02cd, u32::from(retired));
        let status = waited.inspect_err(|_| self.failed |= !retired)?;
        if status != NvStatus::OK {
            // The original cancels the sequence and keeps the PMU's memory.
            self.failed = true;
            return Ok(status);
        }
        if request.len() > 5 {
            io.note(0x4c47_02c3, u32::from(request[5]));
        }
        Ok(match firmware_status(request[5]) {
            NvStatus(0x2a) => NOT_SUPPORTED,
            status => status,
        })
    }

    /// The wait of `execute_on` for the reply of the pending request.
    fn wait_reply<S: Io>(
        &mut self,
        io: &mut S,
        request: &mut [u8],
        timeout: &mut S::Timeout,
        vendor_pre: Option<(u32, u32)>,
    ) -> Result<NvStatus, NvStatus> {
        let done = |transport: &Self| transport.pending.is_some_and(|pending| pending.done);
        let mut iteration = 0u32;
        loop {
            // 4c4702d1 = (iteration << 1) | interrupt_pass, so a wait that never sees an interrupt is
            // distinguishable from one whose service refuses, and from one that times out at once.
            let irq = io.interrupt_pass()?;
            io.note(0x4c47_02d1, (iteration << 1) | u32::from(irq));
            // Observation only (behaviour unchanged): stock's own completion test reads 0x10a050 and
            // 0x10a054 and treats *equal* as done, then waits on IRQSTAT bit 3 (`_nv052279rm`). We
            // watch MSGQ head/tail instead, so record the vendor's pair and the raw status alongside
            // ours — one window then shows which mechanism this PMU actually uses (A101).
            // Tolerant reads: an observation must never change control flow (A74's rule), so a
            // provider that cannot serve these (tests, or a closed register window) records 0xffff_ffff
            // instead of failing the wait.
            let vendor_low = io.read32(0x0010_a050).unwrap_or(0xffff_ffff);
            let vendor_high = io.read32(0x0010_a054).unwrap_or(0xffff_ffff);
            // The vendor's condition, adopted as a success path only when it can mean something: the
            // pair must have been *unequal* at submit and equal now. A pair that was already equal
            // cannot report our command's completion, and pretending otherwise would fabricate a
            // success (02e1 records which case we are in).
            if let Some((pre_low, pre_high)) = vendor_pre {
                if vendor_low == vendor_high && pre_low != pre_high {
                    io.note(0x4c47_02e4, iteration);
                    return Ok(NvStatus::OK);
                }
            }
            io.note(0x4c47_02de, vendor_low);
            io.note(0x4c47_02df, vendor_high);
            let vendor_irq = io.read32(0x0010_a008).unwrap_or(0xffff_ffff);
            io.note(0x4c47_02e0, vendor_irq);
            iteration = iteration.wrapping_add(1);
            if irq {
                self.pass(io, request)?;
            }
            if done(self) {
                return Ok(NvStatus::OK);
            }
            let status = io.timeout_check(timeout, REPLY_CHECK_LINE)?;
            if status != NvStatus::OK {
                io.note(0x4c47_02d2, status.0);
            }
            if status == TIMEOUT {
                if io.interrupt_pass()? {
                    self.pass(io, request)?;
                }
                return Ok(if done(self) { NvStatus::OK } else { TIMEOUT });
            }
            if status != NvStatus::OK {
                return Err(NOT_SUPPORTED);
            }
        }
    }

    /// _nv043191rm -> _nv016743rm for a GPU without SEC2-managed bootstrap:
    /// ask the PMU to start a light-secure Falcon from its authenticated image.
    pub fn falcon_request<S: Io>(
        &mut self,
        io: &mut S,
        falcon: u32,
        flags: u32,
        region: (u32, u32),
    ) -> Result<NvStatus, NvStatus> {
        io.gpu_section(true)?;
        let status = self.falcon_request_body(io, falcon, flags, region);
        io.gpu_section(false)?;
        status
    }

    /// Record WPR ownership only after the PMU acknowledges the region command.
    pub fn register_region<S: Io>(
        &mut self,
        io: &mut S,
        region: (u32, u32),
    ) -> Result<NvStatus, NvStatus> {
        if self.region_sent {
            return Ok(NvStatus::OK);
        }
        if !self.ready {
            return Err(NOT_READY);
        }
        let mut request = region_request(region.0, region.1);
        let status = self.execute(io, &mut request)?;
        self.region_sent = status == NvStatus::OK;
        Ok(status)
    }

    fn falcon_request_body<S: Io>(
        &mut self,
        io: &mut S,
        falcon: u32,
        flags: u32,
        region: (u32, u32),
    ) -> Result<NvStatus, NvStatus> {
        if falcon > 0x1e {
            return Ok(OUT_OF_RANGE);
        }
        if falcon == FALCON_FECS || falcon == FALCON_GPCCS {
            if flags > 7 {
                return Ok(OUT_OF_RANGE);
            }
        } else if flags != 0 {
            return Ok(OUT_OF_RANGE);
        } else if falcon == FALCON_PMU {
            return Ok(NOT_SUPPORTED);
        }
        if self.register_region(io, region)? != NvStatus::OK {
            return Ok(GENERIC);
        }
        let Some(skip_reset) = io.falcon_lookup(falcon)? else {
            return Ok(GENERIC);
        };
        let mut request = bootstrap_request(falcon, !skip_reset);
        Ok(if self.execute(io, &mut request)? == NvStatus::OK {
            NvStatus::OK
        } else {
            GENERIC
        })
    }
}

#[cfg(test)]
#[path = "pmu_fbq_tests.rs"]
mod tests;

#[cfg(test)]
mod run_script_element_tests {
    use super::*;

    /// The layout is the one `_nv016035rm` builds (REA, JOURNAL W26): header bytes at 0..2, the
    /// script inside the element at 0x18, word and byte lengths at 0x718/0x71c.
    #[test]
    fn run_script_element_matches_the_original_layout() {
        let script = [0x0002_0034u32, 0x0000_000a, 0x0003_0020, 0x0000_0001];
        let mut el = [0u8; RUN_SCRIPT_ELEMENT];
        assert_eq!(run_script_element(0x0c, &script, &mut el), Some(RUN_SCRIPT_ELEMENT));
        assert_eq!(el[0], 0x0c, "queue element index");
        assert_eq!(el[1], 0x02);
        assert_eq!(el[2], 0x01);
        assert_eq!(
            u32::from_le_bytes([el[4], el[5], el[6], el[7]]),
            RUN_SCRIPT_ELEMENT as u32,
            "heap handle sits in header bytes 4-7 (dispatcher gate + 0x5ee5 node check, W103a)"
        );
        let mut rest = [0u8; RUN_SCRIPT_OFFSET - 3];
        rest[1] = RUN_SCRIPT_ELEMENT as u8;
        rest[2] = (RUN_SCRIPT_ELEMENT >> 8) as u8;
        assert_eq!(&el[3..RUN_SCRIPT_OFFSET], &rest, "header is zero-filled around the size field");
        assert_eq!(
            u32::from_le_bytes([el[0x18], el[0x19], el[0x1a], el[0x1b]]),
            0x0002_0034,
            "first script word sits at +0x18"
        );
        assert_eq!(
            u32::from_le_bytes([
                el[RUN_SCRIPT_WORDS],
                el[RUN_SCRIPT_WORDS + 1],
                el[RUN_SCRIPT_WORDS + 2],
                el[RUN_SCRIPT_WORDS + 3]
            ]),
            script.len() as u32,
            "length in words at 0x718"
        );
        assert_eq!(
            u32::from_le_bytes([
                el[RUN_SCRIPT_BYTES],
                el[RUN_SCRIPT_BYTES + 1],
                el[RUN_SCRIPT_BYTES + 2],
                el[RUN_SCRIPT_BYTES + 3]
            ]),
            (script.len() * 4) as u32,
            "length in bytes at 0x71c"
        );
    }

    #[test]
    fn run_script_element_refuses_an_oversized_script() {
        let script = [0u32; 0x200]; // 0x800 bytes: beyond the 0x700 tail bound
        let mut el = [0u8; RUN_SCRIPT_ELEMENT];
        assert_eq!(run_script_element(1, &script, &mut el), None);
    }
}
