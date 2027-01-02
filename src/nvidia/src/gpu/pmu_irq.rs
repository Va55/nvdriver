//! GV100 legacy Falcon interrupt service for the synchronous message route.
use super::{bar0_poll::read32_checked_gpu_lost, pmu_init, registers::RegisterIo};
use nv_rs_abi::NvStatus;

const IRQ_SET: u32 = 0x10a000;
const IRQ_CLEAR: u32 = 0x10a004;
const IRQ_STATUS: u32 = 0x10a008;
const IRQ_MASK: u32 = 0x10a018;
const IRQ_DESTINATION: u32 = 0x10a01c;
const MAILBOX: u32 = 0x10a094;
const MARKER: u32 = 0xfeed_feed;
const MESSAGE: u32 = 0x40;

pub trait Handlers {
    fn service_bit_5(&mut self) -> Result<(), NvStatus>;
    fn service_bit_4(&mut self) -> Result<(), NvStatus>;
    fn report_mailbox_marker(&mut self);
}

pub trait Messages {
    fn dispatch(&mut self) -> Result<(), Error>;
    fn queued(&mut self) -> Result<bool, NvStatus>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Access(NvStatus),
    Handler(NvStatus),
    Bootstrap(pmu_init::Error),
    PostInit(NvStatus),
    UncertainWrite(NvStatus),
}

impl Error {
    pub fn status(self) -> NvStatus {
        match self {
            Self::Access(status)
            | Self::Handler(status)
            | Self::PostInit(status)
            | Self::UncertainWrite(status) => status,
            Self::Bootstrap(error) => match error {
                pmu_init::Error::Read(status)
                | pmu_init::Error::TailUncertain(status)
                | pmu_init::Error::CommandMemory(status) => status,
                pmu_init::Error::InvalidFrame | pmu_init::Error::InvalidDmem => NvStatus(0x1f),
                pmu_init::Error::Firmware(_) | pmu_init::Error::AlreadyReceived => NvStatus(0x40),
            },
        }
    }
}

#[derive(Default)]
pub struct Service {
    failure: Option<Error>,
}

impl Service {
    /// Same serialized Falcon owner and acknowledged boot epoch for the
    /// lifetime of this service. On a failed transaction, retain the state
    /// for recovery because handlers or MMIO writes may already have run.
    pub fn run(
        &mut self,
        registers: &mut impl RegisterIo,
        handlers: &mut (impl Handlers + ?Sized),
        messages: &mut impl Messages,
    ) -> Result<u32, Error> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        let result = service(registers, handlers, messages);
        if let Err(error) = result {
            self.failure = Some(error);
        }
        result
    }
}

pub fn read_pending(registers: &mut impl RegisterIo) -> Result<u32, NvStatus> {
    let status = read32_checked_gpu_lost(registers, IRQ_STATUS)?;
    let mask = read32_checked_gpu_lost(registers, IRQ_MASK)?;
    let destination = read32_checked_gpu_lost(registers, IRQ_DESTINATION)?;
    Ok(status & mask & destination)
}

fn service(
    registers: &mut impl RegisterIo,
    handlers: &mut (impl Handlers + ?Sized),
    messages: &mut impl Messages,
) -> Result<u32, Error> {
    let pending = read_pending(registers).map_err(Error::Access)?;
    if pending == 0 {
        return Ok(0);
    }
    if pending & 0x20 != 0 {
        handlers.service_bit_5().map_err(Error::Handler)?;
    }
    let message_irq = pending & MESSAGE != 0;
    let mut marker = false;
    if message_irq {
        marker = read32_checked_gpu_lost(registers, MAILBOX).map_err(Error::Access)? == MARKER;
        if marker {
            registers
                .write32(MAILBOX, 0)
                .map_err(Error::UncertainWrite)?;
        } else {
            messages.dispatch()?;
        }
    }
    // The bound diagnostic predicate _nv052008rm returns false on GV100.
    if pending & 0x10 != 0 {
        handlers.service_bit_4().map_err(Error::Handler)?;
    }
    registers
        .write32(IRQ_CLEAR, pending)
        .map_err(Error::UncertainWrite)?;
    if marker {
        handlers.report_mailbox_marker();
    }
    // Firmware may have queued another message while the IRQ was serviced.
    if message_irq && !marker && messages.queued().map_err(Error::Handler)? {
        registers
            .write32(IRQ_SET, MESSAGE)
            .map_err(Error::UncertainWrite)?;
    }
    Ok(pending)
}

#[cfg(test)]
#[path = "pmu_irq_tests.rs"]
mod tests;
