//! GV100 BAR0 bootstrap access for the legacy PMU's protected-aware DMEM port.
use super::{
    pmu_command_memory::CommandMemory,
    pmu_init::{DmemInitIo, Error, Init, Receiver, MAX_FRAME},
    registers::RegisterIo,
};
use nv_rs_abi::NvStatus;

pub(super) const MESSAGE_HEAD: u32 = 0x10a4c8;
pub(super) const MESSAGE_TAIL: u32 = 0x10a4cc;
const INVALID_ARGUMENT: NvStatus = NvStatus(0x1f);

fn valid_dmem_range(offset: u32, length: usize) -> bool {
    let Ok(length) = u32::try_from(length) else {
        return false;
    };
    offset & 3 == 0
        && length != 0
        && offset
            .checked_add(length)
            .is_some_and(|end| end <= 0x1_0000)
}

fn transfer_status(result: Result<NvStatus, NvStatus>) -> Result<(), NvStatus> {
    match result? {
        NvStatus::OK => Ok(()),
        status => Err(status),
    }
}

/// Stage a command in its retained DMEM allocation. This does not publish a
/// queue cursor. The caller owns the transport lock and retains the reservation
/// until the queue transaction is resolved, even after a partial write.
pub fn write_command(
    registers: &mut impl RegisterIo,
    memory: &CommandMemory,
    offset: u32,
    bytes: &[u8],
) -> Result<(), NvStatus> {
    if !memory.contains_command(offset, bytes.len()) {
        return Err(INVALID_ARGUMENT);
    }
    write_dmem(registers, offset, bytes)
}

pub(super) fn write_dmem(
    registers: &mut impl RegisterIo,
    offset: u32,
    bytes: &[u8],
) -> Result<(), NvStatus> {
    if !valid_dmem_range(offset, bytes.len()) {
        return Err(INVALID_ARGUMENT);
    }
    transfer_status(super::falcon_dmem::write(
        registers,
        super::falcon_dmem::Port::extended(0x10a000),
        offset,
        bytes,
    ))
}

struct BootstrapPort<'a, R>(&'a mut R);

pub(super) fn read_dmem(
    registers: &mut impl RegisterIo,
    offset: u32,
    bytes: &mut [u8],
) -> Result<(), NvStatus> {
    if !valid_dmem_range(offset, bytes.len()) {
        return Err(INVALID_ARGUMENT);
    }
    transfer_status(super::falcon_dmem::read(
        registers,
        super::falcon_dmem::Port::extended(0x10a000),
        offset,
        bytes,
    ))
}

pub(super) fn read_command(
    registers: &mut impl RegisterIo,
    memory: &CommandMemory,
    offset: u32,
    bytes: &mut [u8],
) -> Result<(), NvStatus> {
    if !memory.contains_command(offset, bytes.len()) {
        return Err(INVALID_ARGUMENT);
    }
    read_dmem(registers, offset, bytes)
}

impl<R: RegisterIo> DmemInitIo for BootstrapPort<'_, R> {
    fn read_tail(&mut self) -> Result<u32, NvStatus> {
        self.0.read32(MESSAGE_TAIL)
    }

    fn read_dmem(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), NvStatus> {
        read_dmem(self.0, offset, bytes)
    }

    fn publish_tail(&mut self, tail: u32) -> Result<(), NvStatus> {
        self.0.write32(MESSAGE_TAIL, tail)
    }
}

/// Call with the admitted direct GV100 host-RM DMEM route, port zero,
/// exclusive port access, and an actual pending bootstrap message. The owner
/// establishes the Falcon's extended DMEM mode and live BAR0/D0 prerequisite.
pub fn receive_init(
    receiver: &mut Receiver,
    registers: &mut impl RegisterIo,
    dmem_bytes: u32,
    scratch: &mut [u8; MAX_FRAME],
) -> Result<Init, Error> {
    receiver.receive(&mut BootstrapPort(registers), dmem_bytes, scratch)
}

/// Snapshot the DMEM message queue after closing the active read transaction.
pub fn messages_queued(registers: &mut impl RegisterIo) -> Result<bool, NvStatus> {
    let head = registers.read32(MESSAGE_HEAD)?;
    let tail = registers.read32(MESSAGE_TAIL)?;
    Ok(head != tail)
}

#[cfg(test)]
#[path = "pmu_dmem_tests.rs"]
mod tests;
