// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! Starts FECS and GPCCS on a GP100 with the signed firmware of driver 580.178.04, and takes
//! everything back.
//!
//! The order is that of Linux v6.8 Nouveau for this chip (`nv130_chipset`: `gm200_acr` on
//! `gm200_pmu`, no SEC2): reset GR and PFIFO, set PGRAPH up, let the high-secure ACR on the PMU
//! protect the region. Nouveau's ACR also loads the two falcons out of it. The one of 580.178.04
//! leaves that to the PMU's own firmware, which [`firmware`] starts and asks. [`stop`] puts GR in
//! reset, runs linux-firmware's unload image, which releases the region, and restores the
//! registers. NVIDIA's driver binds to the card again after that; it cannot while a region is still
//! protected.
use super::{
    acr_wpr_region::INDEXED_REGISTER as WPR_INFO,
    bar0_poll::is_pri_fault_word,
    gp100_cold_devinit_pio::{MAILBOX1, SCTL},
    gp100_gr_init::GR_CONFIG,
    gr_golden::FECS_MAILBOX0,
    gv11b_acr,
    legacy_hal::pre_gsp_boot::{
        Gm107FecsError, FALCON_CPUCTL, FECS_FALCON_BASE, GPCCS_FALCON_BASE,
        NV_PMC_ENABLE as PMC_ENABLE,
    },
    ofa_nvjpg::FALCON_SCTL_OFF as FALCON_SCTL,
    pmu_ls_start::{BOOT0, CPUCTL, DMACTL, MAILBOX0},
    registers::RegisterIo,
};
use crate::{mmu::pramin, rmapi::status::TIMEOUT};
use nv_rs_abi::NvStatus;

pub mod checks;
pub mod firmware;
pub mod graphics;
pub mod memory;
pub mod pmu;
pub mod voltage;

use checks::{check_idle, devices, protects, regions, Bounds};
use firmware::PmuFirmware;
use graphics::{ContextSizes, MmuBuffers};
use memory::{AcrImage, Images, Layout};
use voltage::Voltage;

const PMC_ENABLE_FIFO: u32 = 1 << 8;
/// How long firmware may take to answer.
const ANSWER_NS: u64 = 2_000_000_000;

/// Bring-up notes. The codes are those of the first code that started a Tesla P100 this way, so
/// that logs stay comparable.
pub mod note {
    /// 1 once the PMU took the instance block and the unload bootloader, before anything is
    /// protected.
    pub const PMU_PROOF: u32 = 0x4c47_0031;
    /// PMU mailbox 0 after each ACR run; 0 is success.
    pub const ACR_MAILBOX: u32 = 0x4c47_0033;
    /// FECS mailbox 0 once both falcons are ready.
    pub const FECS_READY: u32 = 0x4c47_0046;
    /// FECS mailbox 0, FECS and GPCCS CPUCTL when they do not get ready in time.
    pub const FECS_TIMEOUT: u32 = 0x4c47_0047;
    /// Context sizes: main image, zcull, PM.
    pub const CONTEXT_SIZES: u32 = 0x4c47_004a;
    /// Status of the runlist that made the start refuse the card as busy.
    pub const BUSY_RUNLIST: u32 = 0x4c47_0061;
    /// `NV_PMC_ENABLE` after every engine was enabled.
    pub const PMC_ENABLED: u32 = 0x4c47_0152;
    /// 1 when the PMU wants debug signatures.
    pub const PMU_DEBUG: u32 = 0x4c47_0300;
    /// 1 PMU reset, 2 instance bound, 3 bootloader staged, 4 ACR halted with mailbox 0, 5 region 1
    /// is the one asked for, 6 the PMU is halted in light-secure mode, 7 bound, 8 arguments
    /// written, 9 firmware started, 10 its first message taken, then the requests: 11 region, 12
    /// FECS, 13 GPCCS.
    pub const LOAD_STAGE: u32 = 0x4c47_0310;
    /// Region asked for, then region 1 as read back: start and end, start and limit, >> 16.
    pub const WPR_REQUESTED: u32 = 0x4c47_0313;
    pub const WPR_READ: u32 = 0x4c47_0315;
    /// Result of each try of the unload: 0 or an errno. There is a second one only after a failure.
    pub const UNLOAD_RESULT: u32 = 0x4c47_0317;
    pub const FALCONS_STARTED: u32 = 0x4c47_0318;
    /// The errno of the PMU's reset after a try, only when it failed. An earlier error of the try
    /// hides it in `UNLOAD_RESULT`.
    pub const UNLOAD_RESET: u32 = 0x4c47_0319;
    /// 0x320..=0x32d, see [`readouts`](super::readouts).
    pub const READOUTS: u32 = 0x4c47_0320;
    /// The [`Stage`](super::Stage) about to run; on a failure the stage, then the errno.
    pub const STAGE: u32 = 0x4c47_0330;
    pub const FAILED_STAGE: u32 = 0x4c47_0331;
    pub const FAILED_ERROR: u32 = 0x4c47_0332;
    /// Regions 1 and 2 >> 16: start and limit before the load, then after the unload.
    pub const WPR_BEFORE_AFTER: u32 = 0x4c47_0344;
    /// Steps of [`stop`](super::stop) that failed, 0 for none: bit 0 GR and PFIFO reset, after
    /// which the unload image does not run, 1 MMU buffers, also when they were left alone because
    /// FECS or the PMU may still run, 2 PMU reset or ACR unload, 3 a region is still protected, 4
    /// `NV_PMC_ENABLE`, 5 the reset that stops the PMU's firmware, on a card that answers, 6 a
    /// voltage register changed, 7 one did not read, twice in a row, or the card answers nothing at
    /// all. The first code had it at 0x350, where `gp100_cold_post` has its notes now.
    pub const STOP_FAILURES: u32 = 0x4c47_0360;

    // The start of the PMU's firmware.
    /// The voltage words before the ACR runs: four of the PWM regulator, seven GPIO lines.
    pub const VOLTAGE_BEFORE: u32 = 0x4c47_0367;
    /// PMU SCTL and CPUCTL after the ACR.
    pub const PMU_SCTL: u32 = 0x4c47_036b;
    pub const PMU_CPUCTL: u32 = 0x4c47_036c;
    /// Bit 0 the instance block was bound again, bit 1 the transfer indices were written again.
    pub const PMU_BIND_REPAIRED: u32 = 0x4c47_036e;
    pub const PMU_BOOT_VECTOR: u32 = 0x4c47_0370;
    /// The PMU's clock in kHz.
    pub const PMU_CLOCK: u32 = 0x4c47_0371;
    /// Before it, what it is computed from: the multiplexer, then the divider and the two words of
    /// the PLL if they are in use. All ones for one that does not read.
    pub const PMU_CLOCK_WORDS: u32 = 0x4c47_0372;
    /// Words of the argument block that read back wrong; all ones when none can be read.
    pub const PMU_ARGUMENTS_WRONG: u32 = 0x4c47_0373;
    /// PMU CPUCTL, mailboxes 0 and 1 and IRQSTAT two seconds after the start.
    pub const PMU_RUNNING: u32 = 0x4c47_0374;
    /// From the first message.
    pub const PMU_FALCON_VALUE: u32 = 0x4c47_0377;
    /// Milliseconds until the first message.
    pub const PMU_ANSWER_MS: u32 = 0x4c47_037a;
    /// Comparisons of the voltage words in the two seconds after the start.
    pub const VOLTAGE_CHECKS: u32 = 0x4c47_037b;
    /// The voltage words when one differs from the first ones, all ones for one that does not read,
    /// then the errno of the PMU reset.
    pub const VOLTAGE_CHANGED: u32 = 0x4c47_037c;
    /// The same when none differs and one does not read.
    pub const VOLTAGE_UNREADABLE: u32 = 0x4c47_037d;
    /// Status of the first message and of each request; bit 16 for an error on the driver's side.
    pub const PMU_FIRST_MESSAGE: u32 = 0x4c47_0381;
    pub const REGION_REQUEST: u32 = 0x4c47_0382;
    pub const BOOTSTRAP_REQUEST: u32 = 0x4c47_0383;
    /// SCTL of FECS and GPCCS after the requests.
    pub const GRAPHICS_SCTL: u32 = 0x4c47_0384;
    /// Type of an unexpected event message.
    pub const PMU_EVENT: u32 = 0x4c47_0385;
    /// After the last request or the first failure: irregular messages, refused messages.
    pub const PMU_MESSAGES: u32 = 0x4c47_0386;
    /// PMU IRQSTAT at the same time.
    pub const PMU_INTERRUPTS: u32 = 0x4c47_0387;
    /// After each request: 0 no reply, 1 a short one, which has no status, 2 a whole one.
    pub const REPLY_COPY: u32 = 0x4c47_0388;
}

/// The steps of [`start`] as `note::STAGE` reports them. `Check` comes first; the gaps are steps of
/// the older code that this one does not have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Stage {
    Memory = 0,
    PmuProof = 1,
    Reset = 2,
    Enable = 3,
    MmuBuffers = 5,
    GraphicsInit = 8,
    AcrLoad = 9,
    Falcons = 10,
    Check = 11,
    PmuFirmware = 12,
    Requests = 13,
}

/// Register access with time and notes. `monotonic_ns` must advance across `tick`.
///
/// A write may fail only when the card is gone for good, so that every later access fails too. The
/// kernel's `nv_rs_pci_access` keeps to that: it refuses a register only once the device is removed
/// or disconnected, and neither is ever taken back.
pub trait Host: RegisterIo {
    fn delay_us(&mut self, microseconds: u32);
    fn monotonic_ns(&mut self) -> u64;
    /// Gives the CPU away until the next scheduler tick.
    fn tick(&mut self);
    fn note(&mut self, code: u32, value: u32);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Register(NvStatus),
    /// A register that must read answered with a privilege error, or did not keep its value, or
    /// FECS named a context size that cannot be.
    Fault,
    /// Video memory did not keep what was written.
    Memory,
    Timeout,
    /// A region was protected before the start, or stays protected after the unload.
    Protected,
    /// PFIFO is in use: a runlist has entries, or BAR1 or its USERD window is bound. Or the session
    /// of a [`start`] [needs a stop](Session::needs_stop) first.
    Busy,
    /// The PMU is off, or the device table names no graphics engine.
    Absent,
    /// The firmware images do not fit the falcon or their place.
    Firmware,
    /// ACR mailbox 0 `0x10`: this board accepts none of the signatures.
    Refused,
    /// Any other nonzero ACR mailbox 0.
    Acr(u32),
    /// The PMU's clock is off, or comes from a source that this code does not know.
    Clock,
    /// The PMU's firmware is not in the expected state, or answered something unexpected.
    PmuFirmware,
    /// A voltage register changed while the PMU's firmware ran. The PMU was reset then, see
    /// [`Session::pmu_runs`].
    Voltage,
    /// A voltage register did not read, twice in a row, and none that did had changed. The PMU was
    /// reset then, unless the card answers nothing at all.
    Unreadable,
}

impl From<NvStatus> for Error {
    fn from(status: NvStatus) -> Self {
        if status == TIMEOUT {
            Self::Timeout
        } else {
            Self::Register(status)
        }
    }
}

impl From<pramin::Error> for Error {
    fn from(error: pramin::Error) -> Self {
        match error {
            pramin::Error::Register(status) => Self::Register(status),
            pramin::Error::Address | pramin::Error::Busy => Self::Memory,
        }
    }
}

impl From<gv11b_acr::Error> for Error {
    fn from(error: gv11b_acr::Error) -> Self {
        match error {
            gv11b_acr::Error::Io(status) => status.into(),
            _ => Self::Firmware,
        }
    }
}

impl From<Gm107FecsError> for Error {
    fn from(error: Gm107FecsError) -> Self {
        match error {
            Gm107FecsError::Register(status) => status.into(),
            _ => Self::Fault,
        }
    }
}

impl Error {
    pub const fn errno(self) -> i32 {
        match self {
            Self::Timeout => -110,
            Self::Protected | Self::Busy => -16,
            Self::Absent => -19,
            Self::Firmware | Self::Clock => -22,
            Self::PmuFirmware => -71,
            Self::Register(_)
            | Self::Fault
            | Self::Memory
            | Self::Refused
            | Self::Acr(_)
            | Self::Voltage
            | Self::Unreadable => -5,
        }
    }
}

/// What has to be undone.
#[derive(Debug, Default)]
pub struct Session {
    /// Where everything lies, from the first use of the PMU until everything is put back.
    layout: Option<Layout>,
    regions: [Bounds; 2],
    pmc_enable: u32,
    /// `NV_PMC_ENABLE` bits of GR and PFIFO once they were cycled.
    reset_mask: u32,
    /// What the MMU's buffers were, once they were changed.
    mmu_buffers: Option<MmuBuffers>,
    /// The ACR ran, and no region was read as free since after a reset of the PMU that worked.
    acr_ran: bool,
    /// The last try of a [`stop`] read the regions as free.
    regions_free: bool,
    /// The PMU's firmware was started, and no reset of the PMU worked since.
    pmu_runs: bool,
    /// The settings before the ACR ran.
    voltage: Option<Voltage>,
    protected: bool,
    distrusted: bool,
    voltage_changed: bool,
    unreadable: bool,
}

impl Session {
    /// Whether [`stop`] has work left: after a good [`start`], and after a start or stop that could
    /// not put everything back. The session keeps what the registers were until that is done, also
    /// when no region is protected any more.
    pub fn needs_stop(&self) -> bool {
        self.layout.is_some()
    }

    /// Whether a region outlived a failed [`start`] or [`stop`], or may have, because the bounds did
    /// not read. NVIDIA's driver cannot start the card then. A power cut frees the region; whether
    /// less does is not known. After a good `start` this is false: `stop` releases that region.
    pub fn still_protected(&self) -> bool {
        self.protected
    }

    /// Whether the PMU's firmware may still run: after a good [`start`], and after an error when
    /// the reset of the PMU failed as well. Then nobody may say that it was stopped.
    /// [`check_in_use`] and [`stop`] try the reset again.
    pub fn pmu_runs(&self) -> bool {
        self.pmu_runs
    }

    /// Whether the PMU's firmware must not be started again before somebody has looked at the card:
    /// a voltage register changed, the firmware did not answer as expected, a step failed after it
    /// had started ([`stop_after_failure`] for the steps of the caller), or it could not be
    /// stopped. The next start would take a changed voltage for the normal one. A card that answers
    /// nothing at all is not such a case, see [`unreadable`](Self::unreadable). No call takes this
    /// back, and [`start`] refuses the session. A new session knows nothing of it, so the caller
    /// remembers it for the card.
    pub fn distrusted(&self) -> bool {
        self.distrusted
    }

    /// Whether a voltage register changed, also when a call returned the error of another step. Of
    /// the reasons for [`distrusted`](Self::distrusted) it is the one that concerns the other cards
    /// of the machine as well, because the same firmware runs on them.
    pub fn voltage_changed(&self) -> bool {
        self.voltage_changed
    }

    /// Whether the voltage could not be compared, because a register did not read twice in a row,
    /// or because the card answers nothing at all. Then nobody knows whether the voltage is still
    /// the normal one, so the caller does not start this card again. It says nothing about another
    /// card. When the PMU cannot be reset after such a register and the card still answers, that is
    /// [`distrusted`](Self::distrusted). As with that mark, no call takes this one back and
    /// [`start`] refuses the session.
    pub fn unreadable(&self) -> bool {
        self.unreadable
    }

    /// A step failed although the PMU's firmware ran. On a card that is gone every step fails, so
    /// that says nothing about the firmware.
    fn mark_failed<H: Host>(&mut self, host: &mut H) {
        if gone(host) {
            self.unreadable = true;
        } else {
            self.distrusted = true;
        }
    }
}

/// What a wait looks at: `None` for a privilege error, which is no answer yet.
fn answer<R: RegisterIo>(io: &mut R, register: u32) -> Result<Option<u32>, Error> {
    let value = io.read32(register)?;
    Ok(Some(value).filter(|value| !is_pri_fault_word(*value)))
}

fn read<R: RegisterIo>(io: &mut R, register: u32) -> Result<u32, Error> {
    answer(io, register)?.ok_or(Error::Fault)
}

/// [`read`] with a second try: a single bad answer is not taken for the state of the card.
fn read_twice<R: RegisterIo>(io: &mut R, register: u32) -> Result<u32, Error> {
    read(io, register).or_else(|_| read(io, register))
}

/// Whether the card answers nothing at all, not even its chip id.
fn gone<R: RegisterIo>(io: &mut R) -> bool {
    read_twice(io, BOOT0).is_err()
}

fn mask<R: RegisterIo>(io: &mut R, register: u32, mask: u32, value: u32) -> Result<(), Error> {
    let previous = read(io, register)?;
    Ok(io.write32(register, previous & !mask | value & mask)?)
}

/// As [`mask`], for a register whose value does not matter: whatever it reads as goes back.
fn touch<R: RegisterIo>(io: &mut R, register: u32, bits: u32) -> Result<(), Error> {
    let previous = io.read32(register)?;
    Ok(io.write32(register, previous | bits)?)
}

/// Up to 10 ms in steps of 10 us, for the states a falcon reaches at once.
/// `bar0_poll::Wait` is for one register and an `NvStatus`; these states have an [`Error`].
fn settle<H: Host>(
    host: &mut H,
    mut ready: impl FnMut(&mut H) -> Result<bool, Error>,
) -> Result<(), Error> {
    for _ in 0..1000 {
        if ready(host)? {
            return Ok(());
        }
        host.delay_us(10);
    }
    Err(Error::Timeout)
}

/// Up to 2 s, for firmware to answer.
fn wait<H: Host>(
    host: &mut H,
    mut answer: impl FnMut(&mut H) -> Result<Option<u32>, Error>,
) -> Result<u32, Error> {
    let start = host.monotonic_ns();
    loop {
        if let Some(value) = answer(host)? {
            return Ok(value);
        }
        if host.monotonic_ns().wrapping_sub(start) >= ANSWER_NS {
            return Err(Error::Timeout);
        }
        host.tick();
    }
}

/// How far a boot got: PMU CPUCTL, mailboxes 0 and 1 and SCTL; region 1 raw; the GPC config; FECS
/// CPUCTL and SCTL; GPCCS CPUCTL and SCTL; FECS mailbox 0; `NV_PMC_ENABLE`; PMU DMACTL.
#[inline(never)]
fn readouts<H: Host>(host: &mut H) {
    // Without it the index could not be put back, so the bounds are left out.
    let index = read(host, WPR_INFO).ok().map(|word| word & 0xf);
    for (code, (select, register)) in (note::READOUTS..).zip([
        (0, CPUCTL),
        (0, MAILBOX0),
        (0, MAILBOX1),
        (0, SCTL),
        (2, WPR_INFO),
        (3, WPR_INFO),
        (0, GR_CONFIG),
        (0, FECS_FALCON_BASE + FALCON_CPUCTL),
        (0, FECS_FALCON_BASE + FALCON_SCTL),
        (0, GPCCS_FALCON_BASE + FALCON_CPUCTL),
        (0, GPCCS_FALCON_BASE + FALCON_SCTL),
        (0, FECS_MAILBOX0),
        (0, PMC_ENABLE),
        (0, DMACTL),
    ]) {
        if select != 0 {
            if index.is_none() {
                continue;
            }
            let _ = host.write32(WPR_INFO, select);
        }
        let value = host.read32(register).unwrap_or(u32::MAX);
        host.note(code, value);
    }
    if let Some(index) = index {
        let _ = host.write32(WPR_INFO, index);
    }
}

/// Runs one step under its stage number.
fn step<H: Host, T>(
    host: &mut H,
    stage: Stage,
    run: impl FnOnce(&mut H) -> Result<T, Error>,
) -> Result<T, Error> {
    host.note(note::STAGE, stage as u32);
    let result = run(host);
    if let Err(error) = &result {
        host.note(note::FAILED_STAGE, stage as u32);
        host.note(note::FAILED_ERROR, error.errno() as u32);
        readouts(host);
    }
    result
}

fn run<H: Host>(
    host: &mut H,
    session: &mut Session,
    layout: Layout,
    images: &Images<'_>,
    mut pmu_firmware: PmuFirmware<'_>,
    init_graphics: impl FnOnce(&mut H) -> Result<(), Error>,
) -> Result<ContextSizes, Error> {
    step(host, Stage::Memory, |host| {
        memory::write(host, layout, images)
    })?;
    session.layout = Some(layout);
    step(host, Stage::PmuProof, |host| {
        pmu::prove(host, layout, &images.unload)
    })?;
    step(host, Stage::Reset, |host| {
        let bits = devices(host)?.graphics | PMC_ENABLE_FIFO;
        session.reset_mask = bits;
        graphics::cycle(host, bits)
    })?;
    step(host, Stage::Enable, |host| {
        host.write32(PMC_ENABLE, u32::MAX)?;
        let enabled = host.read32(PMC_ENABLE)?;
        host.note(note::PMC_ENABLED, enabled);
        Ok(())
    })?;
    step(host, Stage::MmuBuffers, |host| {
        session.mmu_buffers = Some(MmuBuffers::read(host)?);
        MmuBuffers::of(layout).write(host)
    })?;
    step(host, Stage::GraphicsInit, init_graphics)?;
    let before = step(host, Stage::AcrLoad, |host| {
        let before = voltage::before(host)?;
        session.voltage = Some(before);
        pmu::load_acr(host, session, layout, &images.load)?;
        Ok(before)
    })?;
    step(host, Stage::PmuFirmware, |host| {
        firmware::start(host, session, layout, &before, &mut pmu_firmware)
    })?;
    step(host, Stage::Requests, |host| {
        firmware::request_graphics(host, layout.surface(), &before, pmu_firmware.transport)
    })?;
    step(host, Stage::Falcons, |host| {
        let sizes = graphics::start_falcons(host, &before)?;
        voltage::check(host, &before)?;
        Ok(sizes)
    })
}

/// Starts FECS and GPCCS. `init_graphics` is PGRAPH's setup
/// ([`gp100_gr_init::init`](super::gp100_gr_init::init)). No channel may exist.
///
/// A card with a protected region, or with PFIFO in use, is refused before anything is changed. To
/// read the bounds of the regions, the selector in `WPR_INFO` is written, and it is put back before
/// the refusal.
///
/// On an error [`stop`] has run already, and its own error is only in the notes. So the caller asks
/// [`Session::needs_stop`] and [`Session::still_protected`] after every error. A session that is
/// [`distrusted`] or [`unreadable`] is refused before the card is touched.
///
/// [`distrusted`]: Session::distrusted
/// [`unreadable`]: Session::unreadable
#[inline(never)]
pub fn start<H: Host>(
    host: &mut H,
    session: &mut Session,
    layout: Layout,
    images: &Images<'_>,
    pmu_firmware: PmuFirmware<'_>,
    init_graphics: impl FnOnce(&mut H) -> Result<(), Error>,
) -> Result<ContextSizes, Error> {
    let marks = [
        (session.voltage_changed, Error::Voltage),
        (session.distrusted, Error::PmuFirmware),
        (session.unreadable, Error::Unreadable),
        // It would take what the last start left behind for the card's own values.
        (session.needs_stop(), Error::Busy),
    ];
    if let Some((_, error)) = marks.into_iter().find(|mark| mark.0) {
        return Err(error);
    }
    let (regions, pmc_enable) = step(host, Stage::Check, |host| {
        // Until the bounds are read.
        session.protected = true;
        let found = regions(host)?;
        session.protected = found.into_iter().any(protects);
        if session.protected {
            return Err(Error::Protected);
        }
        check_idle(host)?;
        Ok((found, read(host, PMC_ENABLE)?))
    })?;
    *session = Session {
        regions,
        pmc_enable,
        ..Session::default()
    };
    let result = run(host, session, layout, images, pmu_firmware, init_graphics);
    if let Err(error) = result {
        match error {
            Error::Voltage => {
                session.distrusted = true;
                session.voltage_changed = true;
            }
            Error::Unreadable => session.unreadable = true,
            _ if session.pmu_runs || error == Error::PmuFirmware => session.mark_failed(host),
            _ => {}
        }
        let _ = stop(host, session, Some(images.unload));
    }
    result
}

/// Compares the voltage while the card is in use. A change stops the PMU for good, and so does a
/// register that does not read twice in a row: `Error::Unreadable`, which concerns this card only.
/// FECS and GPCCS need no PMU, so what runs may end by itself. The marks of the session stay.
///
/// What it finds is returned once. When the PMU could not be stopped then,
/// [`pmu_runs`](Session::pmu_runs) stays true and each further call only tries that again, whatever
/// the voltage is by then, and returns how it went. Without a running PMU firmware this touches
/// nothing and returns `Ok`.
#[inline(never)]
pub fn check_in_use<H: Host>(host: &mut H, session: &mut Session) -> Result<(), Error> {
    let (true, Some(before)) = (session.pmu_runs, &session.voltage) else {
        return Ok(());
    };
    if session.distrusted || session.unreadable {
        let stopped = pmu::stop_firmware(host);
        session.pmu_runs = stopped.is_err();
        // The card may have gone since the first mark.
        session.unreadable |= stopped == Err(Error::Unreadable);
        return stopped;
    }
    let Err((error, stopped)) = voltage::compare(host, before) else {
        return Ok(());
    };
    session.pmu_runs = stopped.is_err();
    if error == Error::Unreadable {
        session.unreadable = true;
    } else {
        session.distrusted = true;
        session.voltage_changed |= error == Error::Voltage;
    }
    Err(error)
}

/// `Error::Protected` also when the bounds cannot be read.
fn check_released<H: Host>(host: &mut H, before: [Bounds; 2]) -> Result<(), Error> {
    let after = regions(host).map_err(|_| Error::Protected)?;
    for (code, (was, now)) in (note::WPR_BEFORE_AFTER..)
        .step_by(4)
        .zip(before.into_iter().zip(after))
    {
        for (code, bound) in (code..).zip([was.0, was.1, now.0, now.1]) {
            host.note(code, (bound >> 16) as u32);
        }
    }
    if after.into_iter().any(protects) {
        return Err(Error::Protected);
    }
    Ok(())
}

/// Takes the PMU back, and with it the region if the ACR ran. Returns how that went, whether the
/// regions are free, and how the last reset of the PMU went. A failed try is repeated once, but not
/// when the board refuses the image: that answer does not change.
///
/// While FECS may run (not `falcons_off`) the image does not. Then the PMU is only reset, and a
/// region that is still protected is left to the next [`stop`].
///
/// Once a try has read the regions as free, the image has nothing to release. So the next try, also
/// in a later [`stop`], only resets the PMU and reads them again. But while no reset has worked,
/// the ACR may still run and protect the region after all. The try after that runs the image; when
/// the second try of a `stop` finds this, that is the first try of the next `stop`.
#[inline(never)]
fn release<H: Host>(
    host: &mut H,
    session: &mut Session,
    layout: Layout,
    unload: Option<AcrImage<'_>>,
    falcons_off: bool,
) -> [Result<(), Error>; 3] {
    let mut attempt = || {
        let run_image = falcons_off && session.acr_ran && !session.regions_free;
        let unloaded = match &unload {
            _ if !run_image => Ok(()),
            Some(unload) => pmu::unload_acr(host, session, layout, unload),
            None => Err(Error::Firmware),
        };
        // In any case. Its error is returned only when there is no earlier one, so a refusal by the
        // board stays one.
        let stopped = pmu::reset(host);
        session.pmu_runs &= stopped.is_err();
        let unloaded = unloaded.and(stopped);
        if run_image {
            if let Err(error) = stopped {
                host.note(note::UNLOAD_RESET, error.errno() as u32);
            }
            let errno = unloaded.map_or_else(Error::errno, |()| 0);
            host.note(note::UNLOAD_RESULT, errno as u32);
        }
        let released = check_released(host, session.regions);
        session.regions_free = released.is_ok();
        session.acr_ran &= stopped.is_err() || released.is_err();
        [unloaded, released, stopped]
    };
    match attempt() {
        done @ ([Ok(()), Ok(()), _] | [Err(Error::Refused), ..]) => done,
        _ => attempt(),
    }
}

/// Puts the MMU's debug buffers back if `off` says that the last resets of GR and of the PMU
/// worked. Otherwise FECS, the PMU's firmware or an image of the ACR may still run. Then they stay
/// as they are, and the error leaves them to the next [`stop`]. Nobody else gets the memory behind
/// them: no allocator has it, see [`Layout`].
#[inline(never)]
fn restore_buffers<H: Host>(
    host: &mut H,
    session: &Session,
    off: Result<(), Error>,
) -> Result<(), Error> {
    match session.mmu_buffers {
        Some(buffers) => off.and_then(|()| buffers.write(host)),
        None => Ok(()),
    }
}

fn restore_enables<H: Host>(host: &mut H, value: u32) -> Result<(), Error> {
    host.write32(PMC_ENABLE, value)?;
    if host.read32(PMC_ENABLE)? != value {
        return Err(Error::Fault);
    }
    Ok(())
}

/// Stops the falcons, releases the region and restores the registers. The caller has stopped every
/// channel. Every step runs even when an earlier one failed, but for two that need FECS off. After
/// a failed reset of GR the unload image does not run, and the MMU's debug buffers stay as they
/// are; those also do under a PMU that could not be stopped. The first error is returned. Without
/// `unload` everything else is put back, but the region stays protected. While the session
/// [needs a stop](Session::needs_stop), another call tries all of it again. When the last one read
/// the region as free, the unload image runs only if it reads as protected after all.
#[inline(never)]
pub fn stop<H: Host>(
    host: &mut H,
    session: &mut Session,
    unload: Option<AcrImage<'_>>,
) -> Result<(), Error> {
    // The first use of the PMU comes before every other change that needs undoing.
    let Some(layout) = session.layout else {
        // `start` changed nothing, so a region that it found is not one this can release.
        return if session.protected {
            Err(Error::Protected)
        } else {
            Ok(())
        };
    };
    let mut failures = 0;
    let mut result = Ok(());
    let mut keep = |bit: u32, outcome: Result<(), Error>| {
        if let Err(error) = outcome {
            // Only the comparisons and the end of the firmware have these two.
            failures |= match error {
                Error::Voltage => 1 << 6,
                Error::Unreadable => 1 << 7,
                _ => 1 << bit,
            };
            result = result.and(outcome);
        }
    };
    // The ACR may still run after a start that failed there, and its unload image after a `stop`
    // that failed. `release` resets the PMU then.
    let mut idle = !session.acr_ran;
    // The PMU's firmware goes first: nothing else may change under it.
    if session.pmu_runs {
        if let Some(before) = &session.voltage {
            keep(5, voltage::check(host, before));
        }
        let stopped = pmu::stop_firmware(host);
        session.pmu_runs = stopped.is_err();
        idle = stopped.is_ok();
        keep(5, stopped);
    }
    // Also when that failed: `release` resets the PMU once more and then runs the unload image.
    let falcons = match session.reset_mask {
        0 => Ok(()),
        bits => graphics::reset(host, bits),
    };
    keep(0, falcons);
    // Under a PMU that may still run, the MMU's buffers wait for the resets of `release`.
    if idle {
        keep(1, restore_buffers(host, session, falcons));
    }
    let [unloaded, released, stopped] = release(host, session, layout, unload, falcons.is_ok());
    keep(2, unloaded);
    keep(3, released);
    if !idle {
        keep(1, restore_buffers(host, session, falcons.and(stopped)));
    }
    if let Some(before) = &session.voltage {
        // Not bit 5: whether the firmware was stopped is known by now, and it may never have run.
        keep(7, voltage::check(host, before));
    }
    // Also when GR was not cycled: the reset of the PMU leaves it on.
    keep(4, restore_enables(host, session.pmc_enable));
    session.distrusted |= failures & (1 << 5 | 1 << 6) != 0;
    session.voltage_changed |= failures & 1 << 6 != 0;
    session.unreadable |= failures & 1 << 7 != 0;
    session.protected = released.is_err();
    // The other bits leave only marks behind, and those stay.
    if failures & 0x1f == 0 {
        session.layout = None;
    }
    host.note(note::STOP_FAILURES, failures);
    if result.is_err() {
        readouts(host);
    }
    result
}

/// [`stop`] after a good start, when the card then failed in a step of the caller. If the PMU's
/// firmware ran, it does not run again before somebody has looked at the card.
///
/// It is for failures that may come from the card: the golden context, a channel that does not
/// start, a register or a falcon that does not answer. A failure that says nothing about the card,
/// such as no memory, no free slot or a file that is missing, takes [`stop`], and the next start
/// may try again. `stop` compares the voltage in both cases. The mark comes last, because it does
/// so only without it.
pub fn stop_after_failure<H: Host>(
    host: &mut H,
    session: &mut Session,
    unload: Option<AcrImage<'_>>,
) -> Result<(), Error> {
    let firmware_ran = session.pmu_runs;
    let result = stop(host, session, unload);
    if firmware_ran {
        session.mark_failed(host);
    }
    result
}

#[cfg(test)]
#[path = "gp100_secure_boot/card_tests.rs"]
pub(in crate::gpu) mod card;
#[cfg(test)]
#[path = "gp100_secure_boot_tests.rs"]
mod tests;
