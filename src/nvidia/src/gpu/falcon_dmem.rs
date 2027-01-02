//! Falcon+1e0 data-memory port shared by Falcon loaders and PMU queues.
use super::{bar0_poll::read32_checked, registers::RegisterIo};
use nv_rs_abi::NvStatus;

const ARGUMENT: NvStatus = NvStatus(0x1f);
const PORT_ERROR: NvStatus = NvStatus(0x3f);
const CONTROL: u32 = 0x1c0;
const DATA: u32 = 0x1c4;
const WRITE: u32 = 1 << 24;
const READ: u32 = 1 << 25;
const PROTECTED: u32 = 1 << 28;
const ERROR_BITS: u32 = 0xe000_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Plain,
    Extended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Port {
    pub base: u32,
    pub mode: Mode,
}

impl Port {
    pub const fn plain(base: u32) -> Self {
        Self {
            base,
            mode: Mode::Plain,
        }
    }

    pub const fn extended(base: u32) -> Self {
        Self {
            base,
            mode: Mode::Extended,
        }
    }

    fn register(self, offset: u32) -> u32 {
        self.base.wrapping_add(offset)
    }
}

fn open(
    io: &mut impl RegisterIo,
    port: Port,
    offset: u32,
    bytes: u32,
    direction: u32,
) -> Result<Result<bool, NvStatus>, NvStatus> {
    if bytes == 0 || offset & 3 != 0 {
        return Ok(Err(ARGUMENT));
    }
    let protected = match port.mode {
        Mode::Plain => false,
        Mode::Extended => {
            let Some(end) = offset.checked_add(bytes) else {
                return Ok(Err(ARGUMENT));
            };
            let boundary = read32_checked(io, port.base.wrapping_add(0x268))? << 8;
            if offset < boundary && boundary < end {
                return Ok(Err(ARGUMENT));
            }
            boundary <= offset
        }
    };
    let control = offset & 0xfffc | direction | if protected { PROTECTED } else { 0 };
    io.write32(port.register(CONTROL), control)?;
    Ok(Ok(protected))
}

fn check(
    io: &mut impl RegisterIo,
    port: Port,
    protected: bool,
) -> Result<Result<(), NvStatus>, NvStatus> {
    if protected && read32_checked(io, port.register(CONTROL))? & ERROR_BITS != 0 {
        return Ok(Err(PORT_ERROR));
    }
    Ok(Ok(()))
}

/// Write through `port`: Plain skips boundary and fault checks; Extended
/// checks both. Outer `Err` is a register access failure (including PRI faults
/// and bus loss on boundary/control reads); the inner status is the port result
/// (`0x1f` for a bad range, `0x3f` for a port error).
pub fn write(
    io: &mut impl RegisterIo,
    port: Port,
    offset: u32,
    bytes: &[u8],
) -> Result<NvStatus, NvStatus> {
    let length = match u32::try_from(bytes.len()) {
        Ok(length) => length,
        Err(_) => return Ok(ARGUMENT),
    };
    let protected = match open(io, port, offset, length, WRITE)? {
        Ok(value) => value,
        Err(status) => return Ok(status),
    };
    let (words, tail) = bytes.as_chunks::<4>();
    for word in words {
        io.write32(port.register(DATA), crate::le::idx::u32(word, 0))?;
        if let Err(status) = check(io, port, protected)? {
            return Ok(status);
        }
    }
    if !tail.is_empty() {
        // Auto-write leaves the address at this word, so preserve its upper bytes.
        // DMEM payload words may legitimately match any 32-bit pattern (including 0xffff_ffff / 0xbad0_xxxx).
        let mut word = [0u8; 4];
        crate::le::idx::put_u32(&mut word, 0, io.read32(port.register(DATA))?);
        if let Err(status) = check(io, port, protected)? {
            return Ok(status);
        }
        crate::le::idx::copy(&mut word[..tail.len()], tail);
        io.write32(port.register(DATA), crate::le::idx::u32(&word, 0))?;
        if let Err(status) = check(io, port, protected)? {
            return Ok(status);
        }
    }
    Ok(NvStatus::OK)
}

/// Read through `port`: Plain skips boundary and fault checks; Extended
/// checks both. Outer `Err` is a register access failure (including PRI faults
/// and bus loss on boundary/control reads); the inner status is the port result
/// (`0x1f` for a bad range, `0x3f` for a port error).
pub fn read(
    io: &mut impl RegisterIo,
    port: Port,
    offset: u32,
    bytes: &mut [u8],
) -> Result<NvStatus, NvStatus> {
    let length = match u32::try_from(bytes.len()) {
        Ok(length) => length,
        Err(_) => return Ok(ARGUMENT),
    };
    let protected = match open(io, port, offset, length, READ)? {
        Ok(value) => value,
        Err(status) => return Ok(status),
    };
    for chunk in bytes.chunks_mut(4) {
        // DMEM payload words may legitimately match any 32-bit pattern (including 0xffff_ffff / 0xbad0_xxxx).
        let mut word = [0u8; 4];
        crate::le::idx::put_u32(&mut word, 0, io.read32(port.register(DATA))?);
        if let Err(status) = check(io, port, protected)? {
            return Ok(status);
        }
        crate::le::idx::copy(chunk, &word[..chunk.len()]);
    }
    Ok(NvStatus::OK)
}

#[cfg(test)]
#[path = "falcon_dmem_tests.rs"]
mod tests;
