//! GV100 light-secure start of SEC2, FECS and GPCCS after the light-secure
//! manager registered them (OBJLSFM InitLocked), and their unload.
//!
//! The three Falcons are started from the images the HS ACR authenticated in
//! the protected region. The driver does not load code: it asks the PMU to
//! bootstrap the Falcon (`Io::lsfm_request`, the manager's `_nv043191rm`,
//! whose body is `pmu_fbq::Transport::falcon_request`), programs the
//! interrupt words and starts the CPU through the alias register.
//!
//! Original chains reproduced here:
//!
//! * SEC2: OBJSEC2 Load `_nv055933rm` (class slot +3f0) -> `_nv055814rm` ->
//!   the Falcon load `_nv028572rm` -> Falcon+128 `_nv028679rm` (the reset
//!   `_nv028467rm` with false, then true) and the OS bootstrap `_nv028391rm`
//!   -> `_nv028398rm`: the boot descriptor (`_nv028530rm`, interface +70
//!   `_nv028829rm` -> `_nv028607rm`, written to DMEM offset 0), Falcon+218
//!   `_nv028531rm` (MAILBOX0 = Falcon+3aa), Falcon+1c8 `_nv028764rm` and the OS
//!   word; then GPU+5c8 `_nv030977rm` on the SEC2 register block.
//! * FECS: FECS object slot +80 `_nv027343rm`: Falcon+128 with true, FECS
//!   object +70 `_nv027634rm` (Graphics+1368 `_nv031679rm` and 0x40910c), the
//!   0x409a20 write, `_nv028391rm` with Falcon+1c8.
//! * GPCCS: GPCCS object slot +98 `_nv029620rm`: `_nv028391rm` with Falcon+1c8
//!   and no reset.
//! * Unload: `_nv027643rm` (FECS) and GPCCS+88 `_nv029887rm` -> Falcon+90
//!   `_nv028773rm` -> `_nv028772rm` -> `_nv028467rm(.., false)`; OBJSEC2 Unload
//!   `_nv055940rm` (class slot +3f8) -> `_nv055939rm`: a command to the SEC2
//!   firmware (`Io::sec2_command`), the wait of SEC2+258 `_nv055947rm` when
//!   SEC2+520 is clear, then Falcon+90, which for SEC2 takes the OBJMC branch
//!   of `_nv028467rm` and leaves the engine disabled in PMC.
//!
//! Compared with original instructions by
//! `tools/check_gpu_falcon_ls_start_binary.py`; the original run with the
//! traced register values equals transcript lines 164966-165083 (SEC2),
//! 166382-166428 (FECS) and 167022-167028 (GPCCS) on every access of the
//! Falcon register blocks. Control reads fail closed with `INVALID_STATE`
//! on PRI faults (`0xbad0_0000..=0xbadf_ffff`) and PCIe bus loss
//! (`0xffff_ffff`) via `bar0_poll::read32_checked` (stock divergence SD-5356,
//! matching `falcon_cpu::start` and `SD-5326` for shared `reset_phase_with`).
//!
//! Register offsets of the Graphics register object are BAR0 offsets on a
//! GV100, so its writes are plain register writes here.
//!
//! What is not reproduced is refused with `Error::Unsupported` before the
//! access it would change: a Falcon that is not light-secure, the resume
//! path, a multi-GPU section, the INIT wait of OBJSEC2+50c, GR instances
//! other than 0 and every branch named at its refusal. The outer `Err` is
//! such a refusal or a provider failure; the inner status is what the
//! original returns.
use super::{
    acr_inputs,
    bar0_poll::read32_checked,
    clock_gating, falcon_dmem,
    nvdec_hs_run::{self as flcn, GpuFlags},
    wpr_blob,
};
use nv_rs_abi::NvStatus;

pub const SEC2_BASE: u32 = 0x8_7000;
pub const FECS_BASE: u32 = 0x40_9000;
pub const GPCCS_BASE: u32 = 0x41_a000;
/// Engine descriptors at Falcon+5ec; the low byte is the instance.
pub const SEC2_ENGINE: u32 = 0x28c4_0800;
pub const FECS_ENGINE: u32 = 0x5ee8_dc00;
pub const GPCCS_ENGINE: u32 = 0x4781_e800;
/// Falcon ids of the light-secure manager (Falcon+608).
pub const ID_FECS: u32 = 2;
pub const ID_GPCCS: u32 = 3;
pub const ID_SEC2: u32 = 7;

/// Falcon registers relative to the base.
pub const IRQMSET: u32 = 0x10;
pub const IRQDEST: u32 = 0x1c;
pub const OS: u32 = 0x80;
pub const HWCFG: u32 = 0x108;
pub const READY_STATE: u32 = 0x294;
pub const ENGINE_RESET: u32 = 0x3c0;
/// Written by the FECS start: Graphics+1368 with index 0 and the FECS
/// object's own register.
pub const FECS_MAILBOX_CLEAR: u32 = 0x40_9840;
pub const FECS_10C: u32 = 0x40_910c;
pub const FECS_A20: u32 = 0x40_9a20;
/// The 0x409a20 word for an image in the memory `_nv000009rm` names (2).
pub const FECS_A20_VALUE: u32 = 0x8000_0002;

pub const BOOT_DESCRIPTOR_BYTES: usize = wpr_blob::BOOT_DESCRIPTOR_BYTES;
/// Offsets of the argument count and address in the boot descriptor.
const DESCRIPTOR_ARGC: usize = 0x4c;
const DESCRIPTOR_ARGV: usize = 0x50;
/// What the SEC2 interface function at +28 (`_nv055734rm`) returns.
pub const SEC2_ARGUMENT_BYTES: u32 = wpr_blob::gv100::SEC2_ARGUMENT_BYTES;
/// Header of the command `_nv055939rm` sends before the Falcon is reset.
pub const SEC2_UNLOAD_UNIT: u8 = 5;
pub const SEC2_UNLOAD_SIZE: u8 = 4;
/// Line `_nv055947rm` passes to the time check.
pub const HALT_CHECK_LINE: u32 = 0x294;
/// What `_nv055904rm`, the SEC2 function `_nv037825rm` reaches, returns.
pub const SEC2_SERVICE_STATUS: NvStatus = NvStatus(0x56);
pub const TIMEOUT: NvStatus = NvStatus(0x65);
pub const GENERIC: NvStatus = NvStatus(0xffff);

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// A provider could not execute.
    Provider(NvStatus),
    /// An original branch this module does not reproduce.
    Unsupported(&'static str),
}

impl From<NvStatus> for Error {
    fn from(status: NvStatus) -> Self {
        Self::Provider(status)
    }
}

fn reset_error(error: flcn::Error) -> Error {
    match error {
        flcn::Error::Provider(status) => Error::Provider(status),
        _ => Error::Unsupported("engine reset through OBJMC"),
    }
}

/// Services beyond the Falcon services of `nvdec_hs_run`.
pub trait Io: flcn::Io {
    /// `_nv043191rm(gpu, OBJLSFM, falcon id, flags, word)`: the request to
    /// the PMU. The executed status; the start only logs a failure.
    fn lsfm_request(&mut self, falcon: u32, flags: u32, word: u32) -> Result<NvStatus, NvStatus>;
    /// `_nv055600rm(gpu, sec2, command, 0, 0, 0, 0)` with a command of the
    /// given unit and size bytes: OBJSEC2+1e8 posts it (after waiting for the
    /// firmware's INIT message when that was not received) and the interface
    /// function +100 waits for the reply. The executed status, which the
    /// unload only logs.
    fn sec2_command(&mut self, unit: u8, size: u8) -> Result<NvStatus, NvStatus>;
    /// `_nv049819rm` in the wait of `_nv055947rm`.
    fn yield_now(&mut self) -> Result<(), NvStatus>;
}

/// A Falcon object the light-secure manager registered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LsFalcon {
    /// base (+548), engine descriptor (+5ec), +3a5, +3a6, +3a7, +3b4 and the
    /// word at +582 (low byte: started; high byte +583: ready).
    pub falcon: flcn::Falcon,
    /// +608.
    pub id: u32,
    /// +564 and +568: the interrupt enable and destination words.
    pub irq_mask: u32,
    pub irq_dest: u32,
    /// +3a2: lazy bootstrap; +3a3: a bootstrap request is due.
    pub byte_3a2: bool,
    pub byte_3a3: bool,
    /// +3a4: the image is not in the protected region (slot +108).
    pub byte_3a4: bool,
    /// +3aa: written to MAILBOX0 by the SEC2 start.
    pub byte_3aa: bool,
    pub byte_3af: bool,
    pub byte_3b7: bool,
    /// +544: the engine has a reset in OBJMC.
    pub byte_544: bool,
    /// +580: the OS is to be started; +584: the Falcon load completed.
    pub byte_580: bool,
    pub byte_584: bool,
    /// +650.
    pub mode: u32,
    /// +3d8 is set: a segment-table image.
    pub image_3d8: bool,
}

impl LsFalcon {
    const fn gv100(base: u32, engine: u32, id: u32, irq_mask: u32, byte_544: bool) -> Self {
        let mut falcon = flcn::Falcon::gv100_nvdec(0);
        falcon.base = base;
        falcon.base2 = 0;
        falcon.engine = engine;
        // _nv005778rm (the Falcon property initializer) for chip HAL 0x23.
        falcon.byte_3a6 = true;
        // _nv043182rm: the manager registered the Falcon.
        falcon.byte_3a7 = true;
        falcon.byte_3a5 = false;
        Self {
            falcon,
            id,
            irq_mask,
            irq_dest: 0xfff2,
            byte_3a2: true,
            byte_3a3: false,
            byte_3a4: false,
            byte_3aa: true,
            byte_3af: false,
            byte_3b7: false,
            byte_544,
            byte_580: true,
            byte_584: false,
            mode: 1,
            image_3d8: false,
        }
    }

    /// The SEC2 Falcon of a GV100 after OBJLSFM Load and OBJACR Load.
    pub const fn gv100_sec2() -> Self {
        Self::gv100(SEC2_BASE, SEC2_ENGINE, ID_SEC2, 0xfff2, true)
    }

    /// The FECS Falcon of GR instance 0 after OBJLSFM Load and the Falcon
    /// call of Graphics StateLoad (`_nv027641rm`, which stores the base).
    pub const fn gv100_fecs() -> Self {
        Self::gv100(FECS_BASE, FECS_ENGINE, ID_FECS, 0xffd2, false)
    }

    /// The GPCCS Falcon of GR instance 0, likewise.
    pub const fn gv100_gpccs() -> Self {
        Self::gv100(GPCCS_BASE, GPCCS_ENGINE, ID_GPCCS, 0xffd2, false)
    }

    /// Falcon+582: the start ran.
    pub const fn started(&self) -> bool {
        self.falcon.word_582 & 0xff != 0
    }

    /// Falcon+583: the firmware is ready.
    pub const fn ready(&self) -> bool {
        self.falcon.word_582 >> 8 != 0
    }
}

/// OBJACR bytes the start reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Acr {
    pub byte_37b: bool,
    pub byte_391: bool,
}

/// What the routines read from the GPU object and from other objects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Environment {
    /// GPU+915, +917, +918, +919, +926.
    pub gpu: GpuFlags,
    /// GPU+908: bits 23:8 clear on an attached GPU (`_nv030927rm`).
    pub gpu_908: u32,
    pub gpu_91d: bool,
    pub gpu_934: bool,
    pub gpu_4de5: bool,
    /// GPU+998 with GPU+69e4 == 4: the resume path of `_nv055814rm`.
    pub resume: bool,
    /// GPU+cac is not 0x20: the per-GPU loops walk other GPUs.
    pub multi_gpu: bool,
    /// GPU+2318, or none.
    pub acr: Option<Acr>,
    /// OBJLSFM+198 (GPU+2310), or none: bit n disables light-secure handling
    /// of Falcon id n (`_nv043190rm`).
    pub lsfm_198: Option<u32>,
    /// GPU+1ea0 is set.
    pub mc_present: bool,
    /// GPU+23c0 is set (absent on a GV100).
    pub gpu_23c0: bool,
    /// Graphics+15a3, read with GPU+4de5.
    pub graphics_15a3: bool,
    /// Byte +23d of the GPU+22c8 object and dword +e0 of its +11c0 object
    /// (zero on a GV100: `gr_level::pg_controls`).
    pub lpwr_23d: bool,
    pub lpwr_controls: u32,
    pub clock: clock_gating::Inputs,
}

/// OBJSEC2 bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sec2Object {
    pub byte_50: bool,
    pub byte_508: bool,
    pub byte_509: bool,
    pub byte_50a: bool,
    /// The Load waits for the firmware's INIT message.
    pub byte_50c: bool,
    /// The Load calls GPU+5c8 on the register block.
    pub byte_50e: bool,
    pub byte_513: bool,
    pub byte_514: bool,
    pub byte_516: bool,
    /// Clear: the unload waits for the halt bit after its command.
    pub byte_520: bool,
    /// The dword +38 of the base object `_nv028391rm` casts the interface
    /// to is not -1 (its constructor `_nv037808rm` stores -1).
    pub service_registered: bool,
}

impl Sec2Object {
    /// As the creator `_nv005735rm`, the property initializer `_nv005840rm`
    /// and ConstructEngine `_nv055607rm` leave it on a GV100.
    pub const GV100: Self = Self {
        byte_50: false,
        byte_508: false,
        byte_509: true,
        byte_50a: true,
        byte_50c: false,
        byte_50e: true,
        byte_513: false,
        byte_514: false,
        byte_516: false,
        byte_520: true,
        service_registered: false,
    };
}

/// What the SEC2 start writes besides register constants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sec2Boot<'a> {
    /// The boot descriptor `_nv028607rm` builds: the one of the composed
    /// region image (`sec2_boot_descriptor`). The argument words are set
    /// again from the configuration register read at the start.
    pub descriptor: &'a [u8; BOOT_DESCRIPTOR_BYTES],
    /// Dword +c of the loader descriptor at Falcon+3e8 (`loader_os_word`).
    pub os_word: u32,
}

/// The boot descriptor of the SEC2 client in a composed region image.
pub fn sec2_boot_descriptor<'a>(
    image: &'a [u8],
    composed: &wpr_blob::Composed,
) -> Option<&'a [u8; BOOT_DESCRIPTOR_BYTES]> {
    let placed = composed
        .clients
        .iter()
        .flatten()
        .find(|placed| placed.falcon_id == ID_SEC2 && placed.boot_descriptor)?;
    let start = placed.placement.bootloader_data_offset as usize;
    image
        .get(start..start.checked_add(BOOT_DESCRIPTOR_BYTES)?)?
        .try_into()
        .ok()
}

/// The word `_nv028398rm` writes to the OS register: dword +c of a decoded
/// loader descriptor record (`wpr_blob::gv100::SEC2_LOADER` for SEC2).
pub fn loader_os_word(record: &[u8]) -> Option<u32> {
    crate::le::get::u32(record, 0xc)
}

fn refuse_common(falcon: &LsFalcon, environment: &Environment) -> Result<(), Error> {
    if environment.multi_gpu {
        return Err(Error::Unsupported("GPU+cac is not 0x20"));
    }
    if falcon.mode.wrapping_sub(2) < 2 {
        return Err(Error::Unsupported("Falcon+650 is 2 or 3"));
    }
    if !falcon.falcon.byte_3a7 {
        return Err(Error::Unsupported("Falcon+3a7 is clear"));
    }
    if falcon.byte_3a4 {
        return Err(Error::Unsupported("Falcon+3a4 is set"));
    }
    Ok(())
}

/// `_nv028539rm(gpu, falcon, first, second)`.
fn interface_enable<S: Io>(
    io: &mut S,
    falcon: &flcn::Falcon,
    first: bool,
    second: bool,
) -> Result<(), NvStatus> {
    let old = read32_checked(io, falcon.base.wrapping_add(flcn::ITFEN))?;
    let mut new = old;
    if falcon.byte_3a6 {
        new = if first { new | 1 } else { new & !1 };
    }
    new = if second { new | 2 } else { new & !2 };
    if new != old {
        io.write32(falcon.base.wrapping_add(flcn::ITFEN), new)?;
    }
    Ok(())
}

/// The SEC2 interface functions `_nv028467rm` calls on its OBJMC branch.
struct Sec2Reset;
impl<S: Io> flcn::Engine<S> for Sec2Reset {
    /// Interface +c8 reaches `_nv055882rm`: the reset register pulse of
    /// OBJSEC2+268, then Falcon+1a0.
    fn slot_c8(
        &mut self,
        io: &mut S,
        falcon: &flcn::Falcon,
        inputs: &flcn::Inputs,
    ) -> Result<(), flcn::Error> {
        let before = read32_checked(io, falcon.base.wrapping_add(ENGINE_RESET))?;
        io.write32(falcon.base.wrapping_add(ENGINE_RESET), before | 1)?;
        let value = match read32_checked(io, falcon.base.wrapping_add(ENGINE_RESET)) {
            Ok(value) => value,
            Err(status) => {
                // SD-5356: restore the pre-pulse word so bit 0 is not left asserted.
                let _ = io.write32(falcon.base.wrapping_add(ENGINE_RESET), before);
                return Err(status.into());
            }
        };
        io.write32(falcon.base.wrapping_add(ENGINE_RESET), value & !1)?;
        flcn::scrub_wait(io, falcon, inputs.gpu)
    }
    /// `_nv028827rm` is empty.
    fn slot_68(&mut self, _: &mut S, _: &flcn::Inputs) -> Result<(), flcn::Error> {
        Ok(())
    }
}

/// `_nv028467rm(gpu, falcon, false)`: the Falcon is taken out of use.
///
/// With Falcon+3a5 clear, or without a reset in OBJMC (Falcon+544 clear or
/// no OBJMC): the interface enables are cleared and every interrupt masked,
/// unless Falcon+3b4 is set. With Falcon+3a5 and an OBJMC reset the engine
/// is disabled in PMC (`nvdec_hs_run::reset_phase_with`). The interface
/// functions +68 and, for FECS and GPCCS, +c8 make no register access here.
fn disable<S: Io>(
    io: &mut S,
    falcon: &mut LsFalcon,
    environment: &Environment,
) -> Result<(), Error> {
    if falcon.falcon.byte_3a5 && falcon.byte_544 && environment.mc_present {
        if falcon.falcon.engine != SEC2_ENGINE {
            return Err(Error::Unsupported(
                "OBJMC reset of a Falcon other than SEC2",
            ));
        }
        let inputs = flcn::Inputs {
            nvdec: None,
            gpu: environment.gpu,
            clock: clock_gating::Inputs {
                gpu_22c8: None,
                gpu_6d41: false,
            },
            clock_table: clock_gating::ChipTable::Gv100,
            load_flags: 0,
            max_imem_words: 0,
            max_vpr_index_writes: 0,
        };
        return flcn::reset_phase_with(io, &mut falcon.falcon, &inputs, false, &mut Sec2Reset)
            .map_err(reset_error);
    }
    if !falcon.falcon.byte_3b4 && falcon.falcon.engine >> 8 != flcn::ENGINE_11CE10 {
        interface_enable(io, &falcon.falcon, false, false)?;
        flcn::interrupt_clear(io, &falcon.falcon).map_err(reset_error)?;
    }
    io.gpu_section(true)?;
    falcon.falcon.word_582 = 0;
    io.gpu_section(false)?;
    Ok(())
}

/// Falcon+128 `_nv028679rm(gpu, falcon, request)` for a light-secure Falcon:
/// `_nv028467rm` with false and with true (which, with Falcon+3a5 clear,
/// only calls the empty interface function +68).
fn slot_128<S: Io>(
    io: &mut S,
    falcon: &mut LsFalcon,
    environment: &Environment,
    request: bool,
) -> Result<(), Error> {
    if !falcon.falcon.byte_3a7 {
        return Err(Error::Unsupported("Falcon+3a7 is clear"));
    }
    falcon.falcon.byte_3a5 = false;
    let lazy = falcon.byte_3a2;
    disable(io, falcon, environment)?;
    if request || lazy {
        falcon.byte_3a3 = true;
    }
    Ok(())
}

/// Falcon+1c8 `_nv028764rm`: the CPU start through the alias register when
/// CPUCTL shows it enabled, else through CPUCTL (Falcon+1d0 `_nv028761rm` is
/// a constant true).
fn slot_1c8<S: Io>(io: &mut S, falcon: &LsFalcon) -> Result<(), Error> {
    if falcon.mode.wrapping_sub(2) < 2 && falcon.byte_3af {
        return Err(Error::Unsupported("Falcon+2a0 start"));
    }
    let base = falcon.falcon.base;
    Ok(super::falcon_cpu::start(io, base)?)
}

/// The DMEM writer Falcon+1e0 as `_nv028530rm` uses it (port 0, write).
fn dmem_write<S: Io>(
    io: &mut S,
    falcon: &flcn::Falcon,
    destination: u32,
    source: &[u8],
) -> Result<NvStatus, NvStatus> {
    falcon_dmem::write(
        io,
        falcon_dmem::Port::extended(falcon.base),
        destination,
        source,
    )
}

/// `_nv028398rm` for SEC2: descriptor, MAILBOX0, CPU start, OS word.
fn start_with_descriptor<S: Io>(
    io: &mut S,
    falcon: &LsFalcon,
    boot: &Sec2Boot<'_>,
) -> Result<(), Error> {
    let base = falcon.falcon.base;
    // _nv028530rm: interface +20 is a constant zero for SEC2; interface +70
    // builds the descriptor, whose argument address is interface +40
    // (_nv028810rm): the DMEM size of Falcon+198 less interface +28.
    let dmem = wpr_blob::dmem_bytes(read32_checked(io, base.wrapping_add(HWCFG))?);
    let mut descriptor = [0u8; BOOT_DESCRIPTOR_BYTES];
    crate::le::idx::copy(&mut descriptor, boot.descriptor);
    crate::le::idx::put_u32(&mut descriptor, DESCRIPTOR_ARGC, 1);
    crate::le::idx::put_u32(
        &mut descriptor,
        DESCRIPTOR_ARGV,
        dmem.wrapping_sub(SEC2_ARGUMENT_BYTES),
    );
    // The writer's status is only logged.
    dmem_write(io, &falcon.falcon, 0, &descriptor)?;
    // Falcon+208 (_nv028529rm) does nothing for a light-secure Falcon;
    // Falcon+218 (_nv028531rm) for an owner that is neither FECS nor GPCCS.
    io.write32(
        base.wrapping_add(flcn::MAILBOX0),
        u32::from(falcon.byte_3aa),
    )?;
    slot_1c8(io, falcon)?;
    io.write32(base.wrapping_add(OS), boot.os_word)?;
    Ok(())
}

/// The OS bootstrap `_nv028391rm(gpu, falcon)` for a light-secure Falcon.
fn bootstrap_os<S: Io>(
    io: &mut S,
    falcon: &mut LsFalcon,
    service_status: Option<NvStatus>,
    boot: Option<&Sec2Boot<'_>>,
) -> Result<NvStatus, Error> {
    if !falcon.falcon.byte_3a7 {
        return Err(Error::Unsupported("Falcon+3a7 is clear"));
    }
    if falcon.byte_3a4 {
        return Err(Error::Unsupported("Falcon+3a4 is set"));
    }
    if !falcon.byte_580 || falcon.ready() {
        return Ok(NvStatus::OK);
    }
    if falcon.byte_3a2 || falcon.byte_3a3 {
        // The flags are the instance byte for FECS and what Falcon+368
        // (_nv028744rm, empty) leaves for GPCCS; both are zero here.
        let flags = match falcon.id {
            ID_FECS => falcon.falcon.engine & 0xff,
            ID_GPCCS | ID_SEC2 => 0,
            _ => return Err(Error::Unsupported("Falcon id")),
        };
        // A failure is logged (line 0x9be) and the start goes on.
        io.lsfm_request(falcon.id, flags, 0)?;
        falcon.byte_3a3 = false;
    }
    // _nv037825rm on the interface's base object, when it has one.
    if let Some(status) = service_status {
        if status != NvStatus::OK {
            return Ok(status);
        }
    }
    let base = falcon.falcon.base;
    io.delay_us(1)?;
    io.write32(base.wrapping_add(IRQMSET), falcon.irq_mask)?;
    io.write32(base.wrapping_add(IRQDEST), falcon.irq_dest)?;
    match falcon.id {
        ID_FECS | ID_GPCCS => slot_1c8(io, falcon)?,
        ID_SEC2 if !falcon.image_3d8 => {
            let boot = boot.ok_or(Error::Unsupported("SEC2 start without its descriptor"))?;
            start_with_descriptor(io, falcon, boot)?;
        }
        _ => return Err(Error::Unsupported("Falcon+d0 start")),
    }
    // Falcon+120 (_nv028554rm) and _nv028539rm(.., true, true).
    if !falcon.falcon.byte_3b4 && read32_checked(io, base.wrapping_add(READY_STATE))? & 0x11 == 0x11
    {
        interface_enable(io, &falcon.falcon, true, true)?;
    }
    io.gpu_section(true)?;
    falcon.falcon.word_582 = falcon.falcon.word_582 & 0xff00 | 1;
    io.gpu_section(false)?;
    if falcon.image_3d8 {
        falcon.falcon.word_582 |= 0x100;
    }
    Ok(NvStatus::OK)
}

/// The Falcon load `_nv028572rm(gpu, falcon, flags)` for a Falcon whose
/// byte +3a2 is clear at entry (SEC2 after `_nv055933rm` stored 0x100 in the
/// word): the class list query does not change the path.
fn falcon_load<S: Io>(
    io: &mut S,
    falcon: &mut LsFalcon,
    environment: &Environment,
    service_status: Option<NvStatus>,
    boot: Option<&Sec2Boot<'_>>,
) -> Result<NvStatus, Error> {
    if falcon.byte_3b7 {
        falcon.byte_584 = true;
        return Ok(NvStatus::OK);
    }
    if falcon.byte_3a2 {
        // 0xffff without an access when the GPU's class list has no class
        // of the engine, an interrupt mask write otherwise.
        return Err(Error::Unsupported("Falcon load with Falcon+3a2 set"));
    }
    // Falcon+60 (_nv028555rm) is a constant true.
    let skip_reset = environment.gpu_934
        && falcon.falcon.byte_3a7
        && environment.acr.is_some_and(|acr| acr.byte_391);
    if !skip_reset {
        slot_128(io, falcon, environment, false)?;
    }
    let status = bootstrap_os(io, falcon, service_status, boot)?;
    if status != NvStatus::OK {
        return Ok(status);
    }
    falcon.byte_584 = true;
    Ok(NvStatus::OK)
}

/// OBJSEC2 Load `_nv055933rm(gpu, sec2, flags)`; `flags` selects nothing on
/// this path.
pub fn sec2_load<S: Io>(
    io: &mut S,
    falcon: &mut LsFalcon,
    sec2: &Sec2Object,
    environment: &Environment,
    boot: &Sec2Boot<'_>,
) -> Result<NvStatus, Error> {
    if sec2.byte_50 {
        return Ok(NvStatus::OK);
    }
    if falcon.id != ID_SEC2 || falcon.falcon.engine != SEC2_ENGINE {
        return Err(Error::Unsupported("not the SEC2 Falcon"));
    }
    refuse_common(falcon, environment)?;
    if environment.acr.is_none_or(|acr| acr.byte_37b) || sec2.byte_508 || !sec2.byte_509 {
        return Err(Error::Unsupported("SEC2 start that is not light-secure"));
    }
    if sec2.byte_516 {
        return Err(Error::Unsupported("OBJSEC2+516"));
    }
    if sec2.byte_50c {
        return Err(Error::Unsupported("OBJSEC2+50c: wait for the INIT message"));
    }
    if environment.resume {
        return Err(Error::Unsupported("resume"));
    }
    if environment.gpu_23c0 {
        return Err(Error::Unsupported("GPU+23c0 object"));
    }
    falcon.byte_3a2 = false;
    falcon.byte_3a3 = true;
    // _nv055814rm.
    if !falcon.byte_584 {
        if sec2.byte_513 && !sec2.byte_514 {
            falcon.byte_580 = false;
        }
        let service = sec2.service_registered.then_some(SEC2_SERVICE_STATUS);
        let status = falcon_load(io, falcon, environment, service, Some(boot))?;
        if status != NvStatus::OK {
            return Ok(status);
        }
        if sec2.byte_513 {
            slot_1c8(io, falcon)?;
        }
    }
    if sec2.byte_50e {
        // _nv028500rm gives the register base; GPU+5c8 is _nv030977rm.
        clock_gating::load_slcg(io, environment.clock, falcon.falcon.base)?;
    }
    Ok(NvStatus::OK)
}

/// What the FECS start reads besides the Falcon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FecsInputs {
    /// The dword Falcon+5e0 points to: the memory the FECS image is kept in
    /// (2 unless bits 15:14 of GPU+5308 override it through `_nv043743rm`).
    pub ucode_target: u32,
}

impl FecsInputs {
    pub const GV100: Self = Self { ucode_target: 2 };
}

fn graphics_falcon(
    falcon: &LsFalcon,
    environment: &Environment,
    id: u32,
    engine: u32,
) -> Result<(), Error> {
    if falcon.id != id || falcon.falcon.engine & !0xff != engine {
        return Err(Error::Unsupported("not this Falcon"));
    }
    refuse_common(falcon, environment)?;
    if falcon.falcon.engine & 0xff != 0 {
        // The manager's lookup `_nv043198rm` and the instance id 0x15.
        return Err(Error::Unsupported("GR instance other than 0"));
    }
    if environment.gpu_4de5 && !environment.graphics_15a3 {
        return Err(Error::Unsupported("GPU+4de5 start"));
    }
    Ok(())
}

/// The FECS start, FECS object slot +80 `_nv027343rm`, for GR instance 0.
pub fn fecs_start<S: Io>(
    io: &mut S,
    falcon: &mut LsFalcon,
    environment: &Environment,
    inputs: FecsInputs,
) -> Result<NvStatus, Error> {
    graphics_falcon(falcon, environment, ID_FECS, FECS_ENGINE)?;
    if inputs.ucode_target != 2 {
        return Err(Error::Unsupported("FECS image outside the default memory"));
    }
    // _nv043190rm is asked here; its answer is used for other instances only.
    slot_128(io, falcon, environment, true)?;
    // FECS object +70, _nv027634rm.
    io.write32(FECS_MAILBOX_CLEAR, u32::MAX)?;
    io.write32(FECS_10C, 0)?;
    io.write32(FECS_A20, FECS_A20_VALUE)?;
    bootstrap_os(io, falcon, None, None)
}

/// The GPCCS start, GPCCS object slot +98 `_nv029620rm`, for GR instance 0.
pub fn gpccs_start<S: Io>(
    io: &mut S,
    falcon: &mut LsFalcon,
    environment: &Environment,
) -> Result<NvStatus, Error> {
    graphics_falcon(falcon, environment, ID_GPCCS, GPCCS_ENGINE)?;
    let disabled = environment
        .lsfm_198
        .is_some_and(|mask| mask >> ID_GPCCS & 1 != 0);
    if disabled || !falcon.falcon.byte_3a7 || environment.acr.is_none_or(|acr| acr.byte_37b) {
        return Err(Error::Unsupported("GPCCS start that is not light-secure"));
    }
    bootstrap_os(io, falcon, None, None)
}

/// Falcon+90 `_nv028773rm(gpu, falcon, flags)`, reached by `_nv027643rm`
/// (FECS), GPCCS+88 `_nv029887rm` and the SEC2 unload. `flags` only selects
/// what happens to the image descriptors (no register access): with bit 0
/// clear they are released (`_nv028478rm`).
pub fn falcon_unload<S: Io>(
    io: &mut S,
    falcon: &mut LsFalcon,
    environment: &Environment,
) -> Result<NvStatus, Error> {
    if environment.multi_gpu {
        return Err(Error::Unsupported("GPU+cac is not 0x20"));
    }
    if falcon.byte_3a4 {
        return Err(Error::Unsupported("Falcon+3a4 is set"));
    }
    if falcon.falcon.byte_3a7 {
        falcon.falcon.byte_3a5 = true;
    }
    // _nv028772rm.
    falcon.byte_584 = false;
    let keep = environment.gpu_934
        && falcon.mode.wrapping_sub(2) < 2
        && environment.acr.is_some_and(|acr| acr.byte_391);
    if keep {
        falcon.falcon.word_582 = 0;
    } else {
        disable(io, falcon, environment)?;
    }
    Ok(NvStatus::OK)
}

/// OBJSEC2 Unload `_nv055940rm(gpu, sec2, flags)`.
///
/// On an attached, running GPU the original first sends the firmware a
/// command (`Io::sec2_command`) and, with OBJSEC2+520 clear, waits for the
/// halt bit; neither result changes what follows. Then Falcon+90.
pub fn sec2_unload<S: Io>(
    io: &mut S,
    falcon: &mut LsFalcon,
    sec2: &Sec2Object,
    environment: &Environment,
) -> Result<NvStatus, Error> {
    if sec2.byte_50 || sec2.byte_508 {
        return Ok(NvStatus::OK);
    }
    if falcon.id != ID_SEC2 || falcon.falcon.engine != SEC2_ENGINE {
        return Err(Error::Unsupported("not the SEC2 Falcon"));
    }
    if environment.multi_gpu {
        return Err(Error::Unsupported("GPU+cac is not 0x20"));
    }
    if environment.gpu_23c0 {
        return Err(Error::Unsupported("GPU+23c0 object"));
    }
    if environment.lpwr_23d && environment.lpwr_controls != 0 {
        return Err(Error::Unsupported("power-gating controls"));
    }
    // _nv055939rm; _nv030214rm is a constant true.
    let gpu = environment.gpu;
    if sec2.byte_509
        && acr_inputs::attached(environment.gpu_908)
        && gpu.byte_915
        && !gpu.byte_917
        && !gpu.byte_918
        && !gpu.byte_919
        && !environment.gpu_91d
    {
        io.timeout_start(0, 0)?;
        io.sec2_command(SEC2_UNLOAD_UNIT, SEC2_UNLOAD_SIZE)?;
        if !sec2.byte_520 {
            // OBJSEC2+258, _nv055947rm(gpu, sec2, 0).
            let mut timeout = io.timeout_start(0, 0)?;
            let mut status = NvStatus::OK;
            loop {
                let control = read32_checked(io, falcon.falcon.base.wrapping_add(flcn::CPUCTL))?;
                if control & flcn::CPUCTL_HALTED != 0 || status == TIMEOUT {
                    break;
                }
                io.yield_now()?;
                status = io.timeout_check(&mut timeout, HALT_CHECK_LINE)?;
            }
        }
    }
    falcon_unload(io, falcon, environment)
}

#[cfg(test)]
#[path = "falcon_ls_start_tests.rs"]
mod tests;
