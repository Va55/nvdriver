// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! The start of the PMU's own firmware, and the requests that load FECS and GPCCS.
//!
//! The ACR of driver 580.178.04 only protects the region. The PMU's firmware, which it
//! authenticated and left ready in the PMU, loads the two falcons out of the region when it is
//! asked to. This module starts it, takes its first message, and sends it exactly the requests of
//! [`REQUESTS`]. It never sends another one, and it writes no clock, voltage, power or fan register
//! (stock divergence SD-262). The firmware could change the voltage by itself, so every step
//! compares it first.
use super::{
    answer,
    memory::{fetch, store_image, store_zeros, Layout, SURFACE_BYTES, SURFACE_VA},
    note,
    pmu::{bind, instance_word, write_transfers, HALTED, INSTANCE_VALID, TRANSFERS},
    read,
    voltage::{self, Voltage},
    Error, Host, Session, ANSWER_NS,
};
use crate::{
    gpu::{
        bar0_poll::is_pri_fault_word,
        ga10x_gsp::UFLUSH_FB_FLUSH as BUS_FLUSH,
        gp100_cold_devinit_pio::{MAILBOX1, SCTL},
        legacy_hal::pre_gsp_boot::{
            start_falcon, FECS_FALCON_BASE, GPCCS_FALCON_BASE, PMU_FALCON_BASE,
        },
        ofa_nvjpg::FALCON_SCTL_OFF as FALCON_SCTL,
        pmu_events::Handler,
        pmu_fbq::{
            self, bootstrap_request, region_request, Transport, COMMAND_ELEMENT, FALCON_FECS,
            FALCON_GPCCS, MESSAGE_ELEMENT, MSGQ_HEAD, MSGQ_OFFSET, MSGQ_TAIL, REQUEST_OFFSET,
        },
        pmu_irq_service::{BIT_EXTERNAL_ERROR, BIT_HALT, BIT_MESSAGE, IRQSTAT},
        pmu_level::{clock_domain_13_classified, ClockDomain13},
        pmu_ls_start::{
            dmem_bytes, Arguments, ARGUMENT_BYTES, BOOTVEC, CPUCTL, DMA_INDEX_VIRTUAL, DMEMC,
            DMEMD, DMEM_BOUNDARY, HWCFG, INSTANCE, IRQSCLR, MAILBOX0, TRANSFER_INDEX,
        },
        pmu_surface_size::GV100_SUPER_SURFACE_BYTES,
        registers::RegisterIo,
    },
    le::{get, idx},
    mmu::placement::DISPLAY_FUSE,
};
use nv_rs_abi::NvStatus;

/// SCTL 1:0 of a falcon in light-secure mode.
const LIGHT_SECURE: u32 = 1;
/// `INSTANCE` without its reserved bits.
const INSTANCE_BITS: u32 = 0x0fff_ffff | INSTANCE_VALID;

/// Everything this driver ever asks of the PMU's firmware, in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Request {
    /// The region the ACR protected: region 1, offset 0.
    Region,
    /// Load a graphics falcon out of the region, after its reset.
    Bootstrap(u32),
}
const REQUESTS: [Request; 3] = [
    Request::Region,
    Request::Bootstrap(FALCON_FECS),
    Request::Bootstrap(FALCON_GPCCS),
];

/// What [`start`](super::start) needs to start the PMU's firmware.
pub struct PmuFirmware<'a> {
    /// The PMU's entry in the region image, see [`boot_vector`].
    pub boot_vector: u32,
    /// A fresh one. It is shut down after the last request.
    pub transport: &'a mut Transport,
}

/// Where the PMU's bootloader starts: `bl_imem_off` of the header that the region image has for
/// falcon 0. `None` when the image holds no PMU firmware.
pub fn boot_vector(image: &[u8]) -> Option<u32> {
    let word = |at: usize| get::u32(image, at);
    for entry in (0..8).map(|index| index * 24) {
        match word(entry)? {
            u32::MAX => return None,
            // Behind the 192-byte signature and four words.
            0 => return word((word(entry + 4)? as usize).checked_add(192 + 16)?),
            _ => {}
        }
    }
    None
}

/// The ACR leaves the PMU halted, in light-secure mode, and still bound to the instance block that
/// maps the surface.
#[inline(never)]
fn check_handover<H: Host>(host: &mut H, layout: Layout) -> Result<(), Error> {
    let mode = read(host, SCTL)?;
    let state = read(host, CPUCTL)?;
    host.note(note::PMU_SCTL, mode);
    host.note(note::PMU_CPUCTL, state);
    if mode & 3 != LIGHT_SECURE || state & HALTED == 0 {
        return Err(Error::PmuFirmware);
    }
    host.note(note::LOAD_STAGE, 6);
    // A register that does not read differs as well, and is written again.
    let mut repaired = 0;
    if host.read32(INSTANCE)? & INSTANCE_BITS != instance_word(layout.instance()) {
        bind(host, layout.instance())?;
        repaired |= 1;
    }
    let mut kept = true;
    for (register, value) in (TRANSFER_INDEX..).step_by(4).zip(TRANSFERS) {
        kept &= host.read32(register)? == value;
    }
    if !kept {
        write_transfers(host)?;
        repaired |= 2;
    }
    host.note(note::PMU_BIND_REPAIRED, repaired);
    host.note(note::LOAD_STAGE, 7);
    Ok(())
}

/// The clock's registers through [`read`], each word in a note.
struct ClockWords<'a, H> {
    host: &'a mut H,
    error: Error,
}

impl<H: Host> RegisterIo for ClockWords<'_, H> {
    fn read32(&mut self, register: u32) -> Result<u32, NvStatus> {
        let word = read(self.host, register);
        let noted = word.unwrap_or(u32::MAX);
        self.host.note(note::PMU_CLOCK_WORDS, noted);
        word.map_err(|error| {
            self.error = error;
            pmu_fbq::GENERIC
        })
    }

    fn write32(&mut self, _register: u32, _value: u32) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

/// The PMU's clock in kHz. Nothing runs in the PMU yet, so no error of this distrusts the card.
#[inline(never)]
fn clock<H: Host>(host: &mut H) -> Result<u32, Error> {
    let mut words = ClockWords {
        host,
        error: Error::Clock,
    };
    match clock_domain_13_classified(&mut words, false, false) {
        Ok(ClockDomain13::Khz(khz)) if khz != 0 => {
            host.note(note::PMU_CLOCK, khz);
            Ok(khz)
        }
        _ => Err(words.error),
    }
}

/// The argument block at the end of the PMU's data memory, as `pmu_ls_start` writes GV100's. That
/// one does not read it back. `pmu_dmem` refuses a block across the boundary, where this one uses
/// the protected mode.
#[inline(never)]
fn write_arguments<H: Host>(host: &mut H) -> Result<(), Error> {
    let khz = clock(host)?;
    let fuse = read(host, DISPLAY_FUSE)?;
    let memory = dmem_bytes(read(host, HWCFG)?);
    let Some(offset) = memory.checked_sub(ARGUMENT_BYTES as u32) else {
        return Err(Error::Firmware);
    };
    let bytes = Arguments {
        cpu_frequency_hz: khz.wrapping_mul(1000),
        surface_address: SURFACE_VA,
        surface_params: DMA_INDEX_VIRTUAL << 29 | GV100_SUPER_SURFACE_BYTES as u32,
        // As on GV100.
        flags: if fuse & 1 == 0 { 4 } else { 0 },
        word_cb0: 0,
    }
    .to_bytes();
    let words = bytes.as_chunks::<4>().0;
    // Above this boundary the port needs its protected mode. One that does not read is taken for
    // none: without its arguments the firmware sends no first message.
    let boundary = answer(host, DMEM_BOUNDARY)?;
    let protected = boundary.is_some_and(|boundary| memory > boundary << 8);
    let mode = if protected { 1 << 28 } else { 0 };
    host.write32(DMEMC, offset & 0xffff | 1 << 24 | mode)?;
    for word in words {
        host.write32(DMEMD, idx::u32(word, 0))?;
        if protected {
            host.read32(DMEMC)?;
        }
    }
    host.write32(DMEMC, offset & 0xffff | 1 << 25)?;
    let (mut wrong, mut hidden) = (0, 0);
    for word in words {
        let value = host.read32(DMEMD)?;
        wrong += u32::from(value != idx::u32(word, 0));
        hidden += u32::from(is_pri_fault_word(value));
    }
    // A light-secure PMU may hide its memory; a word that reads as something else is an error.
    let hidden = hidden == words.len() as u32;
    let noted = if hidden { u32::MAX } else { wrong };
    host.note(note::PMU_ARGUMENTS_WRONG, noted);
    if wrong != 0 && !hidden {
        return Err(Error::Fault);
    }
    host.note(note::LOAD_STAGE, 8);
    Ok(())
}

/// Two seconds with the firmware running, however soon its first message comes: long enough to see
/// a voltage that moves only once the firmware has settled.
#[inline(never)]
fn watch<H: Host>(host: &mut H, surface: u64, before: &Voltage) -> Result<(), Error> {
    let start = host.monotonic_ns();
    let (mut arrived, mut checks) = (false, 0);
    loop {
        voltage::check(host, before)?;
        checks += 1;
        let elapsed = host.monotonic_ns().wrapping_sub(start);
        if !arrived {
            let mut first = [0; 4];
            fetch(host, surface + u64::from(MSGQ_OFFSET), &mut first)?;
            let ends = answer(host, MSGQ_HEAD)?.zip(answer(host, MSGQ_TAIL)?);
            arrived = ends.is_some_and(|(head, tail)| head != tail) || first != [0; 4];
            if arrived {
                host.note(note::PMU_ANSWER_MS, (elapsed / 1_000_000) as u32);
            }
        }
        if elapsed >= ANSWER_NS {
            break;
        }
        host.delay_us(1000);
        host.tick();
    }
    host.note(note::VOLTAGE_CHECKS, checks);
    for register in [CPUCTL, MAILBOX0, MAILBOX1, IRQSTAT] {
        let value = host.read32(register)?;
        host.note(note::PMU_RUNNING, value);
    }
    if !arrived {
        return Err(Error::Timeout);
    }
    if read(host, CPUCTL)? & HALTED != 0 {
        return Err(Error::PmuFirmware);
    }
    Ok(())
}

/// Starts the firmware the ACR left in the PMU and takes its first message. The transport is ready
/// only after `Ok`.
#[inline(never)]
pub fn start<H: Host>(
    host: &mut H,
    session: &mut Session,
    layout: Layout,
    before: &Voltage,
    firmware: &mut PmuFirmware<'_>,
) -> Result<(), Error> {
    voltage::check(host, before)?;
    check_handover(host, layout)?;
    write_arguments(host)?;
    host.note(note::PMU_BOOT_VECTOR, firmware.boot_vector);
    host.write32(BOOTVEC, firmware.boot_vector)?;
    session.pmu_runs = true;
    start_falcon(host, PMU_FALCON_BASE)?;
    host.note(note::LOAD_STAGE, 9);
    watch(host, layout.surface(), before)?;
    if answer(host, IRQSTAT)?.is_some_and(|pending| pending & BIT_MESSAGE != 0) {
        host.write32(IRQSCLR, BIT_MESSAGE)?;
    }
    firmware.transport.set_pascal_command_heads();
    let mut queues = Queues::new(host, layout.surface(), before);
    let received = firmware.transport.receive_init(&mut queues);
    let taken = queues.finish(note::PMU_FIRST_MESSAGE, received);
    if taken.is_err() {
        note_queue(host, firmware.transport);
    }
    taken?;
    let value = firmware.transport.falcon_value();
    host.note(note::PMU_FALCON_VALUE, u32::from(value) << 16);
    let checked = voltage::check(host, before);
    if checked.is_err() {
        firmware.transport.shut_down();
    }
    checked?;
    host.note(note::LOAD_STAGE, 10);
    Ok(())
}

/// Sends [`REQUESTS`]. The firmware runs on afterwards, without another request, until the teardown
/// resets the PMU.
#[inline(never)]
pub fn request_graphics<H: Host>(
    host: &mut H,
    surface: u64,
    before: &Voltage,
    transport: &mut Transport,
) -> Result<(), Error> {
    let mut result = Ok(());
    for (stage, request) in (11..).zip(REQUESTS) {
        result = send(host, surface, before, transport, request);
        if result.is_err() {
            break;
        }
        host.note(note::LOAD_STAGE, stage);
    }
    note_queue(host, transport);
    transport.shut_down();
    result?;
    for base in [FECS_FALCON_BASE, GPCCS_FALCON_BASE] {
        let value = host.read32(base + FALCON_SCTL)?;
        host.note(note::GRAPHICS_SCTL, value);
    }
    Ok(())
}

/// What the queue has seen: messages with a number or checksum out of order, refused ones, and the
/// PMU's pending interrupts.
fn note_queue<H: Host>(host: &mut H, transport: &Transport) {
    host.note(note::PMU_MESSAGES, transport.irregular_messages);
    host.note(note::PMU_MESSAGES, transport.rejected_messages);
    let pending = host.read32(IRQSTAT).unwrap_or(u32::MAX);
    host.note(note::PMU_INTERRUPTS, pending);
}

#[inline(never)]
fn send<H: Host>(
    host: &mut H,
    surface: u64,
    before: &Voltage,
    transport: &mut Transport,
    request: Request,
) -> Result<(), Error> {
    let (code, mut bytes) = match request {
        Request::Region => (note::REGION_REQUEST, region_request(1, 0)),
        Request::Bootstrap(falcon) => (note::BOOTSTRAP_REQUEST, bootstrap_request(falcon, true)),
    };
    let mut queues = Queues::new(host, surface, before);
    let outcome = transport.execute_outcome(&mut queues, &mut bytes);
    let answered = queues.finish(code, outcome.status);
    // A short reply has no status and counts as success here. Whether the firmware of a real card
    // sends one is not known, so it is noted and no error. A falcon that was not loaded does not
    // get ready, and the start ends with a timeout then.
    host.note(note::REPLY_COPY, outcome.reply_copy as u32);
    answered?;
    // A damaged or refused message was in the queue, whatever the request's own answer says.
    if transport.irregular_messages != 0 || transport.rejected_messages != 0 {
        return Err(Error::PmuFirmware);
    }
    voltage::check(host, before)
}

/// The queues of the surface. An event message is refused: none is expected.
struct Queues<'a, H> {
    host: &'a mut H,
    surface: u64,
    voltage: &'a Voltage,
    /// The first error of `host`, which an `NvStatus` cannot name.
    error: Option<Error>,
}

impl<'a, H: Host> Queues<'a, H> {
    fn new(host: &'a mut H, surface: u64, voltage: &'a Voltage) -> Self {
        Self {
            host,
            surface,
            voltage,
            error: None,
        }
    }

    fn keep<T>(&mut self, result: Result<T, Error>) -> Result<T, NvStatus> {
        result.map_err(|error| {
            self.error.get_or_insert(error);
            pmu_fbq::GENERIC
        })
    }

    fn at(&self, offset: u32, bytes: usize) -> Result<u64, NvStatus> {
        let fits = u64::from(offset) + bytes as u64 <= SURFACE_BYTES;
        if fits && offset.is_multiple_of(4) && bytes.is_multiple_of(4) {
            Ok(self.surface + u64::from(offset))
        } else {
            Err(NvStatus::INVALID_ARGUMENT)
        }
    }

    /// Notes how an exchange went: its status, with bit 16 for a failure on this side.
    fn finish(self, code: u32, result: Result<NvStatus, NvStatus>) -> Result<(), Error> {
        let value = match result {
            Ok(status) => status.0,
            Err(status) => 1 << 16 | status.0,
        };
        self.host.note(code, value);
        match (self.error, result) {
            (Some(error), _) => Err(error),
            (None, Ok(NvStatus::OK)) => Ok(()),
            (None, Ok(pmu_fbq::TIMEOUT)) => Err(Error::Timeout),
            (None, _) => Err(Error::PmuFirmware),
        }
    }
}

impl<H: Host> pmu_fbq::Io for Queues<'_, H> {
    type Timeout = u64;

    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let value = read(self.host, offset);
        self.keep(value)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.host.write32(offset, value)
    }

    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        let address = self.at(offset, out.len())?;
        let result = fetch(self.host, address, out);
        self.keep(result)
    }

    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        let address = self.at(offset, bytes.len())?;
        let result = store_image(self.host, address, bytes);
        self.keep(result)
    }

    /// In place: an element is too large for the kernel's stack.
    fn surface_write_command(
        &mut self,
        offset: u32,
        header: &[u8; REQUEST_OFFSET as usize],
        request: &[u8],
    ) -> Result<(), NvStatus> {
        let used = header.len() + request.len();
        let Some(rest) = (COMMAND_ELEMENT as usize).checked_sub(used) else {
            return Err(NvStatus::INVALID_ARGUMENT);
        };
        self.surface_write(offset, header)?;
        self.surface_write(offset + REQUEST_OFFSET, request)?;
        let address = self.at(offset + used as u32, rest)?;
        let result = store_zeros(self.host, address, rest as u64);
        self.keep(result)
    }

    /// The command must be in video memory before the queue head tells the PMU of it.
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        let mut word = [0; 4];
        self.surface_read(0, &mut word)?;
        self.host.write32(BUS_FLUSH, 1)?;
        let result = voltage::wait(self.host, self.voltage, |host| {
            Ok(answer(host, BUS_FLUSH)?.filter(|value| value & 3 == 0))
        });
        self.keep(result).map(|_| ())
    }

    fn timeout_start(&mut self) -> Result<u64, NvStatus> {
        Ok(self.host.monotonic_ns())
    }

    /// Every pass of a wait compares the voltage first.
    fn timeout_check(&mut self, started: &mut u64, _line: u32) -> Result<NvStatus, NvStatus> {
        let checked = voltage::check(self.host, self.voltage);
        self.keep(checked)?;
        self.host.tick();
        let elapsed = self.host.monotonic_ns().wrapping_sub(*started);
        Ok(if elapsed >= ANSWER_NS {
            pmu_fbq::TIMEOUT
        } else {
            NvStatus::OK
        })
    }

    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        let answer = answer(self.host, IRQSTAT);
        let pending = self.keep(answer)?.unwrap_or(0);
        if pending & BIT_HALT != 0 {
            return self.keep(Err(Error::PmuFirmware));
        }
        Ok(pending & (BIT_MESSAGE | BIT_EXTERNAL_ERROR) != 0)
    }

    fn init_done(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }

    fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
        Ok(())
    }

    fn falcon_lookup(&mut self, _falcon: u32) -> Result<Option<bool>, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }

    fn event_time(&mut self) -> Result<u32, NvStatus> {
        Ok(self.host.monotonic_ns() as u32)
    }

    fn event(
        &mut self,
        _handler: Option<&'static Handler>,
        message: &[u8; MESSAGE_ELEMENT as usize],
    ) -> Result<NvStatus, NvStatus> {
        let kind = u32::from(message[5]) << 8 | u32::from(message[6]);
        self.host.note(note::PMU_EVENT, kind);
        self.keep(Err(Error::PmuFirmware))
    }
}

#[cfg(test)]
#[path = "firmware_tests.rs"]
mod tests;
