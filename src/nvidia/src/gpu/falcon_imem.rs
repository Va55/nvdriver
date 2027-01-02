//! Selected GV100005876+2e8=028579 and original028523 IMEM word transfer.
//! Relative Falcon registers only: actual engine/aperture/reset/WPR ownership
//! and successful boot prerequisites belong to the caller. No device is opened.
use super::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// The registers of one Falcon: adds its base address.
pub struct Relative<'a, B> {
    pub io: &'a mut B,
    pub base: u32,
}
impl<B: RegisterIo> RegisterIo for Relative<'_, B> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.io.read32(self.base.wrapping_add(offset))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.io.write32(self.base.wrapping_add(offset), value)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Empty,
    Unaligned,
    Bounds,
    Budget,
    Transport {
        status: NvStatus,
        writes_completed: u32,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transfer {
    pub destination: u32,
    pub bytes: u32,
    pub secure: u32,
    pub tag: u32,
    pub port: u8,
}
/// The caller supplies the real bounded bootloader image; trailing bytes below
/// one word are ignored as in028523. All validation precedes register writes.
pub fn load<B: RegisterIo>(
    io: &mut B,
    source: &[u8],
    transfer: Transfer,
    max_words: u32,
) -> Result<u32, Error> {
    if transfer.bytes == 0 {
        return Err(Error::Empty);
    }
    if transfer.destination & 3 != 0 {
        return Err(Error::Unaligned);
    }
    let words = transfer.bytes >> 2;
    if words > max_words {
        return Err(Error::Budget);
    }
    let source = source.get(..words as usize * 4).ok_or(Error::Bounds)?;
    let words = source.as_chunks::<4>().0.iter();
    send(io, transfer, words.map(|word| crate::le::idx::u32(word, 0)))
}
/// Loads 256-byte blocks for the callers that fill the last block with zeros. `tag` is the number of the
/// first block, not its address. An empty source sets the port and writes no block.
pub fn load_blocks<B: RegisterIo>(
    io: &mut B,
    source: &[u8],
    destination: u32,
    secure: bool,
    tag: u32,
) -> Result<(), NvStatus> {
    let transfer = Transfer {
        destination,
        bytes: 0,
        secure: u32::from(secure),
        tag: tag << 8,
        port: 0,
    };
    let words = (0..source.len().div_ceil(256) * 64).map(|index| crate::le::u32(source, index * 4));
    match send(io, transfer, words) {
        Err(Error::Transport { status, .. }) => Err(status),
        _ => Ok(()),
    }
}
/// The one write sequence of the IMEM port: control, then a tag before each 64 words. Returns the number of
/// register writes.
fn send<B: RegisterIo>(
    io: &mut B,
    transfer: Transfer,
    words: impl Iterator<Item = u32>,
) -> Result<u32, Error> {
    let control = (u32::from(transfer.port) + 0x18) * 0x10;
    let mut written = 0;
    write_words(
        &mut |offset, value| {
            io.write32(offset, value)
                .map_err(|status| Error::Transport {
                    status,
                    writes_completed: written,
                })?;
            written += 1;
            Ok(())
        },
        control,
        transfer.secure & 1 != 0,
        transfer.destination,
        transfer.tag,
        words,
    )?;
    Ok(written)
}

/// The IMEM write sequence of `_nv028579rm` / `s_imemCopyTo_TU102`, the same on every falcon v4 core: `IMEMC`
/// (`control`) with auto-increment and the secure bit, then `IMEMT` with the block tag (from `tag >> 8`, one more
/// every 256 bytes) before each block's words on `IMEMD`. `words` are whole words, zero-filled by the caller where
/// a block is padded. The callers differ in what they check first and in how a register write can fail (`E`), not
/// in this sequence.
pub(crate) fn write_words<E>(
    write: &mut impl FnMut(u32, u32) -> Result<(), E>,
    control: u32,
    secure: bool,
    destination: u32,
    tag: u32,
    words: impl Iterator<Item = u32>,
) -> Result<(), E> {
    write(
        control,
        u32::from(secure) << 28 | (destination & 0xfffc) | 0x01000000,
    )?;
    let mut tag = tag >> 8;
    for (index, word) in words.enumerate() {
        if index & 63 == 0 {
            write(0x188, tag & 0xffff)?;
            tag = tag.wrapping_add(1);
        }
        write(control + 4, word)?;
    }
    Ok(())
}
/// Original028470 derives the final IMEM placement from bootloader metadata
/// (tag12) and the actual Falcon HWCFG read at relative108. Returns the actual
/// virtual boot entry separately from the physical IMEM transfer destination.
/// Malformed undersized IMEM is rejected rather than wrapping the hardware
/// destination. No caller-supplied guessed capacity or ready state is created.
pub fn bootloader_transfer(
    metadata: &[u8],
    code: &[u8],
    hardware_config: u32,
) -> Result<(Transfer, u32), Error> {
    let metadata = metadata.get(..16).ok_or(Error::Bounds)?;
    let entry = crate::le::idx::u32(metadata, 0).wrapping_shl(8);
    let bytes = crate::le::idx::u32(metadata, 12);
    if bytes == 0 {
        return Err(Error::Empty);
    }
    if bytes & 255 != 0 {
        return Err(Error::Unaligned);
    }
    if bytes as usize > code.len() {
        return Err(Error::Bounds);
    }
    let pages = hardware_config & 511;
    let destination = pages.checked_sub(bytes >> 8).ok_or(Error::Bounds)? * 256;
    Ok((
        Transfer {
            destination,
            bytes,
            secure: 0,
            tag: entry,
            port: 0,
        },
        entry,
    ))
}

#[cfg(test)]
#[path = "falcon_imem_tests.rs"]
mod tests;
