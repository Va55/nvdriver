//! GP106 SEC2 HS loader leaves of _nv028470rm.
//! The caller owns reset, the bound VID instance and its visible page tables.
//! Loading and CPU start are separate so a failed load cannot start the CPU.
use super::{bar0_poll::read32_checked, falcon_imem, registers::RegisterIo};
use nv_rs_abi::NvStatus;

pub const BASE: u32 = 0x87000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Register(NvStatus),
    Loader(falcon_imem::Error),
}
impl From<NvStatus> for Error {
    fn from(status: NvStatus) -> Self {
        Self::Register(status)
    }
}

/// Code decoded from SEC2 bundle tag 0x23; entry is tag 0x12's first dword.
pub struct Loader<'a> {
    code: &'a [u8],
    metadata: [u8; 16],
    max_words: u32,
}
impl<'a> Loader<'a> {
    pub fn new(code: &'a [u8], entry_page: u32, max_words: u32) -> Result<Self, Error> {
        let bytes =
            u32::try_from(code.len()).map_err(|_| Error::Loader(falcon_imem::Error::Bounds))?;
        let mut metadata = [0; 16];
        crate::le::idx::put_u32(&mut metadata, 0, entry_page);
        crate::le::idx::put_u32(&mut metadata, 12, bytes);
        // Validate the decoded record independently of the live IMEM capacity.
        falcon_imem::bootloader_transfer(&metadata, code, 511).map_err(Error::Loader)?;
        if bytes / 4 > max_words {
            return Err(Error::Loader(falcon_imem::Error::Budget));
        }
        Ok(Self {
            code,
            metadata,
            max_words,
        })
    }

    /// _nv028452rm -> GP106 +1e0 _nv028457rm, ordinary +621=0
    /// _nv028456rm branch; then HWCFG, _nv028523rm, MAILBOX0 and BOOTVEC.
    /// No CPU start is issued here. On a transport error the caller retains
    /// its bound resources and must recover the engine before releasing them.
    pub fn load<R: RegisterIo>(&self, io: &mut R, descriptor: &[u8; 0x54]) -> Result<(), Error> {
        io.write32(BASE + 0x1c0, 0x0100_0000)?;
        for word in descriptor.as_chunks::<4>().0 {
            io.write32(BASE + 0x1c4, crate::le::idx::u32(word, 0))?;
        }
        // stock divergence SD-5366: fail closed on PRI faults / bus loss in
        // HWCFG before computing the transfer or loading IMEM.
        let hardware = read32_checked(io, BASE + 0x108)?;
        let (transfer, entry) =
            falcon_imem::bootloader_transfer(&self.metadata, self.code, hardware)
                .map_err(Error::Loader)?;
        falcon_imem::load(
            &mut falcon_imem::Relative { io, base: BASE },
            self.code,
            transfer,
            self.max_words,
        )
        .map_err(Error::Loader)?;
        io.write32(BASE + 0x40, 0xfe)?;
        io.write32(BASE + 0x104, entry)?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "gp106_sec2_boot_tests.rs"]
mod tests;
