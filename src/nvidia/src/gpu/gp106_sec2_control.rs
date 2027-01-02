//! Selected GP106 SEC2 reset, VID context binding and HS completion leaves.
//! The owner supplies the actual FIFO-derived PMC enable mask and timeout
//! services. These interfaces do not construct a GPU or authenticate firmware.
use super::{
    bar0_poll::{is_bus_loss_word, is_pri_error_word, read32_checked},
    gp106_sec2_boot::BASE,
    registers::RegisterIo,
};
use crate::{mmu::gp106_sec2::Mapping, rmapi::status::INVALID_STATE};
use nv_rs_abi::NvStatus;

pub const TIMEOUT: NvStatus = NvStatus(0x65);

pub trait Io: RegisterIo {
    type Timer;
    /// Original _nv059509rm with duration=0, flags=0 (configured default).
    fn timeout_start(&mut self) -> Result<Self::Timer, NvStatus>;
    /// Original _nv059505rm; executed status is distinct from transport error.
    fn timeout_check(&mut self, timer: &mut Self::Timer, line: u32) -> Result<NvStatus, NvStatus>;
    fn delay_us(&mut self, us: u32) -> Result<(), NvStatus>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BindStatus {
    pub request: Option<NvStatus>,
    pub finish: Option<NvStatus>,
}

fn bind_wait<I: Io>(io: &mut I, request: bool) -> Result<NvStatus, NvStatus> {
    let mut timer = io.timeout_start()?;
    loop {
        let done = if request {
            let pending = read32_checked(io, BASE + 8)? & 8 != 0;
            let state = read32_checked(io, BASE + 0xdc)? >> 12 & 7;
            pending && state == 5
        } else {
            read32_checked(io, BASE + 0xdc)? & 0x7000 == 0
        };
        let status = io.timeout_check(&mut timer, 0x2a5)?;
        if status == TIMEOUT {
            for offset in [0xa4, 8, 0xdc] {
                io.read32(BASE + offset)?;
            }
            return Ok(status);
        }
        // _nv049819rm is empty on this path. Timeout wins over done.
        if done {
            if request {
                let value = read32_checked(io, BASE + 4)?;
                io.write32(BASE + 4, value | 8)?;
            }
            return Ok(status);
        }
    }
}

/// _nv028759rm, DMA index 1, owned contiguous VID instance. The caller has
/// completed reset and made the Mapping's page tables visible. The original
/// void binder discards wait statuses; return them for the owner to record,
/// preserving the original second-wait ordering and timeout diagnostic reads.
/// Fails closed with `INVALID_STATE` on PRI-fault or bus-loss control reads.
pub fn bind<I: Io>(io: &mut I, mapping: &Mapping, skip_wait: bool) -> Result<BindStatus, NvStatus> {
    let value = read32_checked(io, BASE + 0x48)?;
    io.write32(BASE + 0x48, value | 1)?;
    let value = read32_checked(io, BASE + 0x604)?;
    io.write32(BASE + 0x604, value & !4)?;
    io.write32(
        BASE + 0x54,
        ((mapping.address(0) >> 12) as u32 & 0x0fff_ffff) | 0x4000_0000,
    )?;
    let value = read32_checked(io, BASE + 0x90)?;
    io.write32(BASE + 0x90, value | 0x1_0000)?;
    let value = read32_checked(io, BASE + 0xa4)?;
    io.write32(BASE + 0xa4, value | 8)?;
    let mut result = BindStatus {
        request: None,
        finish: None,
    };
    if !skip_wait {
        let request = bind_wait(io, true)?;
        result.request = Some(request);
        if request != TIMEOUT {
            let value = read32_checked(io, BASE + 0x58)?;
            io.write32(BASE + 0x58, value | 2)?;
            result.finish = Some(bind_wait(io, false)?);
        }
    }
    Ok(result)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResetFields {
    pub capable: bool, // Falcon+3a0, sticky when HWCFG1[5:4] == 3
    pub flag_3ab: bool,
    pub byte_5d4: u8,
    pub byte_5d5: u8,
    pub word_582: u16,
}
#[derive(Clone, Copy, Debug)]
pub struct ResetInputs {
    /// One enable bit from the actual KernelFifo/OBJMC translation. It is not
    /// a fixed GP106 constant; the core never substitutes a V100 mask.
    pub enable_mask: u32,
    pub boot0: u32,
    pub interrupt_managed: bool, // Falcon+3a6
}
impl ResetInputs {
    pub(super) fn validate(self) -> Result<(), ResetError> {
        if self.enable_mask.count_ones() != 1 {
            return Err(ResetError::EnableMask);
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetError {
    EnableMask,
    Service(NvStatus),
}
impl From<NvStatus> for ResetError {
    fn from(status: NvStatus) -> Self {
        Self::Service(status)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResetStatus {
    pub interface_scrub: Option<NvStatus>,
    pub engine_scrub: Option<NvStatus>,
}

/// Reads a SEC2 register while its PMC enable state is `enabled`.
///
/// PCIe bus loss (`0xffff_ffff`) fails closed with `INVALID_STATE` in every
/// state. While SEC2 is enabled, PRI-error words (`0xbad0_0000..=0xbadf_ffff`)
/// also fail closed. While SEC2 is disabled, a PRI-error word returns
/// `Ok(None)` so callers skip the affected write or end the scrub poll instead
/// of fabricating `0` as an RMW input or writing the error word back.
// stock divergence SD-5334
fn read_sec2<I: Io>(io: &mut I, offset: u32, enabled: bool) -> Result<Option<u32>, NvStatus> {
    if enabled {
        return read32_checked(io, offset).map(Some);
    }
    let value = io.read32(offset)?;
    if is_bus_loss_word(value) {
        return Err(INVALID_STATE);
    }
    if is_pri_error_word(value) {
        return Ok(None);
    }
    Ok(Some(value))
}

fn scrub<I: Io>(io: &mut I, enabled: bool) -> Result<NvStatus, NvStatus> {
    if let Some(value) = read_sec2(io, BASE + 0x40, enabled)? {
        io.write32(BASE + 0x40, value)?;
    }
    let mut timer = io.timeout_start()?;
    let mut status = NvStatus::OK;
    while let Some(dmactl) = read_sec2(io, BASE + 0x10c, enabled)? {
        if dmactl & 6 == 0 {
            break;
        }
        status = io.timeout_check(&mut timer, 0x56)?;
        if status != NvStatus::OK {
            if status == TIMEOUT {
                io.read32(BASE + 0x10c)?;
            }
            break;
        }
    }
    Ok(status)
}

fn pulse<I: Io>(io: &mut I, enabled: bool) -> Result<NvStatus, NvStatus> {
    // GP106 OBJSEC2+268 _nv055862rm, reached by interface+c8, followed
    // by that interface wrapper's Falcon+1a0 _nv028785rm.
    if let Some(value) = read_sec2(io, BASE + 0x3c0, enabled)? {
        io.write32(BASE + 0x3c0, value | 1)?;
        let value = read_sec2(io, BASE + 0x3c0, enabled)?.ok_or(INVALID_STATE)?;
        io.write32(BASE + 0x3c0, value & !1)?;
    }
    scrub(io, enabled)
}

/// _nv028467rm's privileged, single physical GPU, present OBJMC/engine path.
/// GP106 MC+158 is _nv043618rm; its single-engine mask is supplied by the
/// owner. Original scrub timeouts are logged and the sequence continues;
/// expose them explicitly, without treating the void reset as a ready grant.
/// Fails closed with `ResetError::Service(INVALID_STATE)` on PCIe bus-loss reads
/// in every state and on PRI-error reads while SEC2 is enabled (or on the
/// deassert read of `0x3c0` after a valid assert write). While SEC2 is disabled,
/// PRI-error words skip the affected `0x3c0`/`0x40` write and end the `0x10c`
/// poll without fabricating `0`. See `docs/STOCK_DIVERGENCES.md` (`SD-5334`).
pub fn reset<I: Io>(
    io: &mut I,
    fields: &mut ResetFields,
    inputs: ResetInputs,
    enable: bool,
) -> Result<ResetStatus, ResetError> {
    inputs.validate()?;
    let mask = inputs.enable_mask;
    let mut result = ResetStatus {
        interface_scrub: None,
        engine_scrub: None,
    };
    let current = read32_checked(io, 0x200)?;
    if !enable {
        if current & mask != 0 {
            let old = read32_checked(io, BASE + 0x48)?;
            let next = old & !(2 | u32::from(inputs.interrupt_managed));
            if next != old {
                io.write32(BASE + 0x48, next)?;
            }
            io.delay_us(1)?;
            io.write32(BASE + 0x14, u32::MAX)?;
            let value = read32_checked(io, 0x200)?;
            io.write32(0x200, value & !mask)?;
            io.delay_us(2)?;
            result.interface_scrub = Some(pulse(io, false)?);
            io.read32(0x200)?;
        }
        fields.word_582 = 0;
        return Ok(result);
    }
    result.interface_scrub = Some(pulse(io, current & mask != 0)?);
    let value = read32_checked(io, 0x200)?;
    io.write32(0x200, value | mask)?;
    io.delay_us(2)?;
    let config = read32_checked(io, BASE + 0x12c)?;
    if config >> 4 & 3 == 3 {
        fields.capable = true;
    }
    fields.byte_5d5 = (config >> 4 & 3) as u8;
    let again = read32_checked(io, BASE + 0x12c)?;
    fields.flag_3ab = config >> 30 & 1 != 0;
    fields.byte_5d4 = (again << 4 | (again & 255) >> 6) as u8;
    result.engine_scrub = Some(scrub(io, true)?);
    io.read32(0x200)?;
    io.write32(BASE + 0x84, inputs.boot0)?;
    Ok(result)
}

/// _nv028782rm with the HS runner's default duration and flags. A halt read
/// precedes the timeout check. Return the last timer status, or OK when
/// the first read finds HALTED. TIMEOUT ends the loop immediately.
/// Fails closed with `INVALID_STATE` on PRI-fault or bus-loss `CPUCTL` reads.
pub fn wait_halt<I: Io>(io: &mut I) -> Result<NvStatus, NvStatus> {
    let mut timer = io.timeout_start()?;
    let mut status = NvStatus::OK;
    while read32_checked(io, BASE + 0x100)? & 0x10 == 0 {
        status = io.timeout_check(&mut timer, 0x76)?;
        if status == TIMEOUT {
            break;
        }
    }
    Ok(status)
}

/// Actual VM/mapping services consumed after a successful native halt. Each
/// method must finish its named operation before returning; transport errors
/// leave the owner's partial teardown state retained for recovery. A provider
/// with multiple release substeps must retain their progress internally.
pub trait Retire: Io {
    fn unmap_image(&mut self) -> Result<(), NvStatus>;
    fn unpin_space(&mut self) -> Result<(), NvStatus>;
    fn destroy_space(&mut self) -> Result<(), NvStatus>;
    fn release_instance(&mut self) -> Result<(), NvStatus>;
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunState {
    pub running: bool,
    pub mapped: bool,
    pub pinned: bool,
    pub space: bool,
    pub instance: bool,
}
/// Retire mapped/pinned/space/instance resources in reverse acquisition order
/// without polling Falcon halt or modifying IRQ registers.
pub fn retire_resources<I: Retire>(io: &mut I, state: &mut RunState) -> Result<(), NvStatus> {
    if state.mapped {
        io.unmap_image()?;
        state.mapped = false;
    }
    if state.pinned {
        io.unpin_space()?;
        state.pinned = false;
    }
    if state.space {
        io.destroy_space()?;
        state.space = false;
    }
    if state.instance {
        io.release_instance()?;
        state.instance = false;
    }
    Ok(())
}

/// _nv028781rm's single-mapping path with successful teardown services.
/// A nonzero final halt status retains all resources. Completed service
/// stages are tracked separately so recovery can resume at the failed release.
pub fn finish<I: Retire>(io: &mut I, state: &mut RunState) -> Result<NvStatus, NvStatus> {
    if !state.running {
        return Ok(NvStatus::OK);
    }
    let status = wait_halt(io)?;
    if status != NvStatus::OK {
        return Ok(status);
    }
    io.write32(BASE + 4, 0)?;
    retire_resources(io, state)?;
    state.running = false;
    Ok(status)
}

#[cfg(test)]
#[path = "gp106_sec2_control_tests.rs"]
mod tests;
