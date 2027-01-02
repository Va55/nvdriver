//! Functions of other objects that the GV100 PMU start (`pmu_ls_start`), the
//! queue transport (`pmu_fbq`), the interrupt service (`pmu_irq_service`) and
//! the PMU unload (`pmu_unload`) call, as far as a GV100 first open and
//! shutdown reach them:
//!
//! - ClockManager+198 `_nv021004rm` for clock domain 0x13, whose frequency
//!   the PMU argument block carries (`_nv051947rm`);
//! - OBJFUSE+150 `_nv028946rm`;
//! - the function PMU Load calls through the GCX child (`_nv029092rm`);
//! - KernelBus+4a8 `_nv039391rm` with KernelBus+390 `_nv039387rm`;
//! - the gates of the synchronous request `_nv052461rm`;
//! - the pending decision of an interrupt service pass (`_nv052478rm` ->
//!   `_nv037739rm`) for the PMU engine;
//! - the MemorySystem function `_nv044310rm` of the PMU unload, with the
//!   Lpwr function `_nv043006rm` it brackets its work with;
//! - the boot vector and OS word of the PMU image descriptor, and bytes of
//!   the PMU object as its GV100 initialisers leave them.
//!
//! Compared with the original instructions by
//! `tools/check_gpu_pmu_level_binary.py`. What a function does not reproduce
//! is refused (`NOT_SUPPORTED` as the outer error), never approximated.
use super::{
    bar0_poll::read32_checked_gpu_lost,
    clock_gating::Object22c8,
    firmware_pack::Pack,
    firmware_unpack::{self, Limits, Workspace},
    gr_level::{self, FuseDiagnostics},
    registers::RegisterIo,
    wpr_blob,
};
use nv_rs_abi::NvStatus;

pub const INVALID_STATE: NvStatus = NvStatus(0x40);
pub const TIMEOUT: NvStatus = NvStatus(0x65);
pub const NOT_READY: NvStatus = NvStatus(0x55);
pub const GPU_LOST: NvStatus = NvStatus(0xf);

/// Registers of clock domain 0x13 on a GV100: the multiplexer, its divider
/// input, and the configuration and coefficient words of the PLL behind it.
pub const CLOCK_MUX: u32 = 0x13_7190;
pub const CLOCK_DIVIDER: u32 = 0x13_7280;
pub const CLOCK_PLL_CONFIG: u32 = 0xe800;
pub const CLOCK_PLL_COEFFICIENT: u32 = 0xe804;
/// Frequency of the fixed source object the schematic builder creates.
pub const CLOCK_SOURCE_KHZ: u32 = 27000;
/// Mask and value pairs of the multiplexer (`.rodata` table of 14 entries):
/// the first pair the register word satisfies selects the input.
pub const CLOCK_MUX_TABLE: [(u32, u32); 14] = [
    (0x1700_0003, 2),
    (0x1700_0003, 0x100_0002),
    (0x1700_0003, 0x200_0002),
    (0x1700_0003, 0x300_0002),
    (0x1700_0003, 0x400_0002),
    (0x1700_0003, 0x500_0002),
    (0x1700_0003, 0x600_0002),
    (0x1700_0003, 0x700_0002),
    (0x1003_0003, 0),
    (0x1003_0003, 0x1_0000),
    (0x1003_0003, 0x2_0000),
    (0x1003_0003, 0x3_0000),
    (0x1000_0103, 3),
    (0x1000_0103, 0x103),
];
/// Multiplexer inputs: the fixed source, the divider behind the PLL at
/// 0xe800, and three inputs that are not reproduced (3 and 0xb: objects read
/// by `_nv021051rm`; 0xd: a second divider with the PLL at 0xe820).
const INPUT_SOURCE: usize = 8;
const INPUT_DIVIDER: usize = 0xc;
const INPUTS_NOT_REPRODUCED: [usize; 3] = [3, 0xb, 0xd];

/// ClockManager+198 `_nv021004rm(gpu, clk, 0x13, &frequency, 0, 0)` on the
/// schematic ClockManager+138 `_nv020155rm` builds for a GV100, for the first
/// read of the domain after the schematic was built or invalidated (every
/// register cache marked for reading: `_nv021109rm`).
///
/// The domain object (`_nv021042rm`) reads its multiplexer `_nv021062rm`:
/// register 0x137190 selects an input through `CLOCK_MUX_TABLE`. Input 0xc
/// is the divider `_nv021061rm` (register 0x137280, bits 5:0 plus 2 in half
/// steps) fed by the PLL `_nv021066rm` (0xe800 bit 0 enable, bit 1 refused
/// unless GPU+90e or GPU+4de2; 0xe804 bits 7:0 and 15:8 the divider and the
/// multiplier of the 27000 kHz source). Input 8 is that source itself. An
/// input the schematic leaves empty gives status 0x40; a word no pair
/// matches gives frequency 0 with status 0.
///
/// Outcome of reading clock domain 0x13 before `_nv051947rm` applies its own
/// zero-frequency refusal. Callers that substitute a fallback source need the
/// distinction between an unconfigured selection and an invalid PLL, which the
/// original status `0x40` folds together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockDomain13 {
    /// The frequency in kHz; zero when the multiplexer word matched no table pair.
    Khz(u32),
    /// The multiplexer selects an input the schematic leaves empty.
    AlternateMux,
    /// The divider's PLL configuration or divider/multiplier coefficients are invalid.
    InvalidPll,
}

/// Classified form of `clock_domain_13_khz`: identical register accesses and
/// outer refusals, but it separates an alternate multiplexer input from an
/// invalid PLL so only the former may use a fallback clock source.
pub fn clock_domain_13_classified<S: RegisterIo>(
    io: &mut S,
    gpu_90e: bool,
    gpu_4de2: bool,
) -> Result<ClockDomain13, NvStatus> {
    let word = read32_checked_gpu_lost(io, CLOCK_MUX)?;
    let Some(input) = CLOCK_MUX_TABLE
        .iter()
        .position(|&(mask, value)| word & mask == value)
    else {
        return Ok(ClockDomain13::Khz(0));
    };
    if input == INPUT_SOURCE {
        return Ok(ClockDomain13::Khz(CLOCK_SOURCE_KHZ));
    }
    if INPUTS_NOT_REPRODUCED.contains(&input) {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    if input != INPUT_DIVIDER {
        return Ok(ClockDomain13::AlternateMux);
    }
    let divider = read32_checked_gpu_lost(io, CLOCK_DIVIDER)?;
    let config = read32_checked_gpu_lost(io, CLOCK_PLL_CONFIG)?;
    let coefficient = read32_checked_gpu_lost(io, CLOCK_PLL_COEFFICIENT)?;
    let mut pll = 0u32;
    if config & 1 != 0 {
        let mut status = NvStatus::OK;
        if config & 2 != 0 && !gpu_90e && !gpu_4de2 {
            status = INVALID_STATE;
        }
        let (m, n) = (coefficient & 0xff, coefficient >> 8 & 0xff);
        if m == 0 || n == 0 {
            status = INVALID_STATE;
        }
        if status != NvStatus::OK {
            return Ok(ClockDomain13::InvalidPll);
        }
        pll = n.wrapping_mul(CLOCK_SOURCE_KHZ) / m;
    }
    let steps = (divider & 0x3f) + 2;
    Ok(ClockDomain13::Khz(pll.wrapping_mul(2) / steps))
}

/// The inner value is what `_nv051947rm` receives: the status, or the
/// frequency in kHz (it refuses 0 itself). Inputs 3, 0xb and 0xd are outer
/// refusals after the register read.
pub fn clock_domain_13_khz<S: RegisterIo>(
    io: &mut S,
    gpu_90e: bool,
    gpu_4de2: bool,
) -> Result<Result<u32, NvStatus>, NvStatus> {
    Ok(match clock_domain_13_classified(io, gpu_90e, gpu_4de2)? {
        ClockDomain13::Khz(khz) => Ok(khz),
        ClockDomain13::AlternateMux | ClockDomain13::InvalidPll => Err(INVALID_STATE),
    })
}

/// Fuse word of id 0xff00003b in OBJFUSE+118 `_nv029006rm`; bit 0 is the field.
pub const FUSE_PMU_WORD: u32 = 0xc04;

/// OBJFUSE+150 `_nv028946rm(gpu, fuse, &byte)`: status and the byte it
/// stores. With GPU+92b clear it queries id 0xff00003b through OBJFUSE+118
/// (`gr_level::fuse_read`: the Jtag function, then register 0x21c04) and
/// stores whether the field is zero. `_nv051947rm` sets flag bit 2 of the PMU
/// argument block when the status is 0 and the byte is set.
///
/// With GPU+92b set the original asks the GPU function at +868 instead; that
/// is not reproduced.
pub fn fuse_slot_150<S: RegisterIo + FuseDiagnostics>(
    io: &mut S,
    gpu_92b: bool,
    gpu_4de4: bool,
    jtag_108: bool,
) -> Result<(NvStatus, bool), NvStatus> {
    if gpu_92b {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let word = gr_level::fuse_read(io, gpu_4de4, jtag_108, FUSE_PMU_WORD)?;
    Ok((NvStatus::OK, word & 1 == 0))
}

/// GCX+1ef as the GV100 property initialiser `_nv005780rm` leaves it: GCX
/// InitLocked `_nv029250rm` then creates the child with `_nv006498rm`.
pub const GV100_GCX_1EF: bool = false;

/// What PMU Load calls when a GCX object exists (GPU+22c0; it does on a
/// GV100): slot +30 of the object at GCX+258, the thunk `_nv003596rm` to
/// `_nv029092rm`. With GPU+998 clear it returns 0 without doing anything.
/// With it set it maps up to five PMU surfaces the child's constructor
/// allocated (`_nv052610rm`); that is not reproduced.
pub const fn gcx_child_slot_30(gpu_998: bool) -> Result<NvStatus, NvStatus> {
    if gpu_998 {
        Err(NvStatus::NOT_SUPPORTED)
    } else {
        Ok(NvStatus::OK)
    }
}

/// What KernelBus+4a8 `_nv039391rm` and KernelBus+390 `_nv039387rm` test.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BusGates {
    pub gpu_e00: bool,
    pub gpu_4de7: bool,
    pub gpu_52f9: bool,
    pub gpu_91c: bool,
    pub gpu_915: bool,
    pub gpu_917: bool,
    /// The 16-bit word GPU+918 (bytes +918 and +919).
    pub gpu_918: u16,
    pub gpu_91e: bool,
    pub gpu_926: bool,
    /// KernelBus+acbc.
    pub bus_acbc: bool,
    /// KernelBus+acd8 (1 from the GV100 property initialiser): a flush with
    /// bit 0 reads through the flush pointer.
    pub bus_acd8: bool,
    /// KernelBus+acd0 or, when that is null, KernelBus+7c48 is not null: the
    /// CPU mapping of the BAR2 flush page exists.
    pub flush_pointer: bool,
}

impl BusGates {
    /// A GPU that is present and running with BAR2 bound and its flush page
    /// mapped (`mmu::bar2_setup`).
    pub const fn running(flush_pointer: bool) -> Self {
        Self {
            gpu_e00: false,
            gpu_4de7: false,
            gpu_52f9: false,
            gpu_91c: false,
            gpu_915: true,
            gpu_917: false,
            gpu_918: 0,
            gpu_91e: false,
            gpu_926: false,
            bus_acbc: false,
            bus_acd8: true,
            flush_pointer,
        }
    }
}

/// What a flush does on one GPU, in this order.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BusFlush {
    /// The GPU section of `_nv039391rm` is entered and left around the body.
    pub section: bool,
    /// `mfence`.
    pub fence: bool,
    /// One 32-bit read through the flush pointer: the first word of the
    /// BAR2 flush page (`mmu::bar2_setup::flush_page_read`).
    pub bar2_read: bool,
    /// The flush pointer is missing: assertion 0x225, status 0x40 from
    /// KernelBus+390 (which `_nv039391rm` does not pass on) and nothing more.
    pub asserted: bool,
    /// One read of register 0x700000.
    pub pramin_read: bool,
}

/// Register the flush reads for argument bit 2.
pub const PRAMIN: u32 = 0x70_0000;

/// KernelBus+4a8 `_nv039391rm(gpu, bus, argument)` on a single GPU (GPU+cac
/// == 0x20): PMU Load passes 1 after the instance block initialisation, the
/// command post passes 3. Its status is 0 on every path (only a 0x65 from
/// KernelBus+390 would be passed on, and that body returns 0 or 0x40).
pub const fn kernel_bus_flush(argument: u32, gates: &BusGates) -> BusFlush {
    let mut flush = BusFlush {
        section: false,
        fence: false,
        bar2_read: false,
        asserted: false,
        pramin_read: false,
    };
    if gates.gpu_e00 && !gates.gpu_4de7 {
        return flush;
    }
    flush.section = true;
    if gates.gpu_e00 && gates.gpu_52f9 {
        return flush;
    }
    if gates.gpu_91c {
        flush.fence = true;
        return flush;
    }
    flush.fence = argument & 2 != 0;
    if gates.gpu_917
        || gates.gpu_918 != 0
        || gates.gpu_926
        || gates.gpu_91e
        || !gates.gpu_915
        || gates.bus_acbc
    {
        return flush;
    }
    if argument & 1 != 0 && gates.bus_acd8 {
        if !gates.flush_pointer {
            flush.asserted = true;
            return flush;
        }
        flush.bar2_read = true;
    }
    flush.pramin_read = argument & 4 != 0;
    flush
}

/// What `_nv052461rm` tests before it posts anything.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RequestGate {
    pub gpu_917: bool,
    /// The 16-bit word GPU+918.
    pub gpu_918: u16,
    pub gpu_926: bool,
    pub gpu_c98: bool,
    pub gpu_d78: bool,
    /// Byte +48 of the object at PMU+b08 (set by the halt handler
    /// `_nv052476rm` when GPU+9a9 is set).
    pub kernel_48: bool,
}

/// The gates of `_nv052461rm` that end a request before the queue is
/// touched: `Some(status)` is what the original returns then. A GPU that is
/// lost or in reset (GPU+917, +918/+919, +926) makes it return 0 without
/// sending. `None`: the request goes on to the readiness test of the
/// kernel-side object and the size test (`pmu_fbq`: `NOT_READY`,
/// `TOO_LARGE`) and the post. The halted test follows the readiness test in
/// the original and gives the same status.
///
/// With GPU+d78 set and GPU+c98 clear the original asks the PCI presence
/// test `_nv030949rm`; that is not reproduced (outer error). The test
/// answering "absent" gives 0xf.
pub const fn request_gate(gate: &RequestGate) -> Result<Option<NvStatus>, NvStatus> {
    if gate.gpu_917 || gate.gpu_918 != 0 || gate.gpu_926 {
        return Ok(Some(NvStatus::OK));
    }
    if !gate.gpu_c98 && gate.gpu_d78 {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    if gate.kernel_48 {
        return Ok(Some(NOT_READY));
    }
    Ok(None)
}

/// What an interrupt service pass tests before it samples anything.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PassGate {
    pub gpu_915: bool,
    pub gpu_917: bool,
    /// The 16-bit word GPU+918.
    pub gpu_918: u16,
    pub gpu_926: bool,
    pub gpu_69e4: u32,
}

/// BOOT0, read by `_nv013843rm` before its liveness tests.
pub const BOOT0: u32 = 0;
/// The stall interrupt word `_nv037628rm` samples.
pub const PMC_INTR_0: u32 = 0x100;

/// The part of one interrupt service pass of a request wait (`_nv052478rm`
/// -> `_nv037739rm` with the engine set {0xe, 2, 1, 7}) that decides whether
/// the PMU class's interrupt service runs: `_nv013843rm` reads BOOT0 (an
/// all-ones value is only reported) and ends the pass for a GPU that is
/// lost or in reset; `_nv037630rm` ends it with GPU+69e4 == 3 and otherwise
/// samples the stall word 0x100 (Intr+3b0 `_nv037628rm`), which
/// `_nv037524rm` translates through the interrupt table. `pmu_pmc_mask` is
/// the PMC mask of the table row of engine 0xe (`intr_table::Row::pmc`).
///
/// Not part of this function, and not needed to decide about the PMU: the
/// pending augmenter Intr+3a8 `_nv037553rm` (OBJTMR+1b0 reads 0x9100 for
/// engine 1; `_nv037568rm` samples the MMU fault status for engine 0x2e when
/// a KernelGmmu object exists), the thermal poll before the pass and the
/// services of the engines 1, 2 and 7. In the original the PMU service is
/// reached through the service registry at Intr+430; with that registry
/// empty `_nv013844rm` asserts and services nothing. `stall_scope` holds the
/// whole pass for a caller that has the registry.
pub fn interrupt_pass<S: RegisterIo>(
    io: &mut S,
    gate: &PassGate,
    pmu_pmc_mask: u32,
) -> Result<bool, NvStatus> {
    // BOOT0 is read unguarded because `_nv013843rm` only reports an all-ones
    // value and ends the pass via `gate.gpu_915`.
    io.read32(BOOT0)?;
    if !gate.gpu_915 || gate.gpu_917 || gate.gpu_918 != 0 || gate.gpu_926 {
        return Ok(false);
    }
    if gate.gpu_69e4 == 3 {
        return Ok(false);
    }
    Ok(read32_checked_gpu_lost(io, PMC_INTR_0)? & pmu_pmc_mask != 0)
}

/// Whether the Lpwr function `_nv043006rm(gpu, lpwr, enable)` does anything.
/// It returns 0 at once unless the PMU is initialised (Falcon+583 through
/// the object at PMU+b08) and not halted (that object's byte +48), the
/// Lpwr+11c0 object exists and either control 9 is listed in its dword +e0
/// or control 4 is listed and supports feature 0x100000 (`_nv042917rm`).
/// Otherwise it switches the controls 4, 5 and 9 through `_nv042849rm` or
/// `_nv042853rm` and takes or releases PMU mutex 7.
///
/// On a GV100 the dword +e0 is zero from the Lpwr constructor on
/// (`gr_level::pg_controls`), so the function never acts.
pub const fn lpwr_043006_acts(
    pmu_ready: bool,
    kernel_48: bool,
    controls: Option<u32>,
    features_4: u32,
) -> bool {
    let Some(controls) = controls else {
        return false;
    };
    pmu_ready
        && !kernel_48
        && (gr_level::lpwr_feature_supported(controls, features_4, 4, 0x10_0000)
            || controls >> 9 & 1 != 0)
}

/// The register MemorySystem+b10 `_nv044754rm` reads: bits 4:0 count the LTCs.
pub const LTC_COUNT: u32 = 0x12_006c;
/// Register objects `_nv044445rm` builds on a GV100: 16 LTCs and the
/// broadcast unit.
pub const LTC_BASE: u32 = 0x14_0000;
pub const LTC_STRIDE: u32 = 0x2000;
pub const LTC_OBJECTS: u32 = 16;
pub const LTC_BROADCAST: u32 = 0x17_e000;
/// Broadcast command word, per-LTC slice count (bits 31:28) and the status
/// word of slice 0; a slice is 0x200 further.
pub const LTC_COMMAND: u32 = 0x26c;
pub const LTC_SLICES: u32 = 0x480;
pub const LTC_SLICE_STATUS: u32 = 0x46c;
pub const LTC_SLICE_STRIDE: u32 = 0x200;
pub const LTC_WAIT_LINE: u32 = 0x2fe;

/// Services of `memory_system_044310`.
pub trait MemoryIo: RegisterIo {
    type Timeout;
    /// The GPU timeout record with the default interval and flags zero
    /// (`_nv059509rm(gpu+1e08, &timeout, 0, 0)`).
    fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus>;
    fn timeout_check(
        &mut self,
        timeout: &mut Self::Timeout,
        line: u32,
    ) -> Result<NvStatus, NvStatus>;
    /// `_nv049819rm`.
    fn yield_now(&mut self) -> Result<(), NvStatus>;
    /// `_nv043006rm(gpu, lpwr, enable)`; see `lpwr_043006_acts`.
    fn lpwr_043006(&mut self, enable: bool) -> Result<NvStatus, NvStatus>;
}

/// `_nv053908rm`: poll until the masked word reads zero; only a timeout
/// (0x65) from the check ends the wait otherwise.
fn ltc_wait<S: MemoryIo>(io: &mut S, register: u32, mask: u32) -> Result<NvStatus, NvStatus> {
    let mut timeout = io.timeout_start()?;
    loop {
        if read32_checked_gpu_lost(io, register)? & mask == 0 {
            return Ok(NvStatus::OK);
        }
        io.yield_now()?;
        if io.timeout_check(&mut timeout, LTC_WAIT_LINE)? == TIMEOUT {
            return Ok(TIMEOUT);
        }
    }
}

/// `_nv044310rm(gpu, MemorySystem, mode)`, which the PMU unload calls with
/// mode 0 before its detach command (`pmu_unload::Io::memory_system_quiesce`).
///
/// Order: the LTC count (register 0x12006c bits 4:0); mode 0 selects command
/// 1, mode 1 command 2, any other mode returns 0x1f; the Lpwr function with
/// `true` when an Lpwr object exists (a non-zero status is returned); the
/// command written to the broadcast unit (0x17e26c); then per LTC the slice
/// count (LTC+480 bits 31:28) and per slice a wait until the command's bit
/// reads clear in the slice's status word (LTC+46c + 0x200 * slice). A wait
/// that times out ends that LTC's slices and the next LTC follows. Finally
/// the Lpwr function with `false`. The status is that of the last wait.
///
/// An LTC index beyond the register objects (16) is skipped as the original
/// skips it (`_nv045002rm` fails, no slices).
pub fn memory_system_044310<S: MemoryIo>(
    io: &mut S,
    mode: u32,
    lpwr_present: bool,
) -> Result<NvStatus, NvStatus> {
    let count = read32_checked_gpu_lost(io, LTC_COUNT)? & 0x1f;
    let command = match mode {
        0 => 1,
        1 => 2,
        _ => return Ok(NvStatus::INVALID_ARGUMENT),
    };
    if lpwr_present {
        let status = io.lpwr_043006(true)?;
        if status != NvStatus::OK {
            return Ok(status);
        }
    }
    io.write32(LTC_BROADCAST + LTC_COMMAND, command)?;
    let mut status = NvStatus::OK;
    for ltc in 0..count.min(LTC_OBJECTS) {
        let base = LTC_BASE + LTC_STRIDE * ltc;
        let slices = read32_checked_gpu_lost(io, base + LTC_SLICES)? >> 28;
        for slice in 0..slices {
            status = ltc_wait(
                io,
                base + LTC_SLICE_STATUS + LTC_SLICE_STRIDE * slice,
                command,
            )?;
            if status == TIMEOUT {
                break;
            }
        }
    }
    if lpwr_present {
        io.lpwr_043006(false)?;
    }
    Ok(status)
}

/// Bytes of the PMU object after the property initialiser `_nv005852rm`, the
/// class constructor `_nv051986rm` (GV100 body `_nv052503rm` of PMU+330) and
/// ConstructEngine `_nv051982rm`.
///
/// +42b and +5c7: the 0x19d0-byte buffer exists (`pmu_ls_start::Inputs::buffer`,
/// `pmu_unload::Inputs::buffer_mapped`).
pub const GV100_PMU_42B: bool = true;
pub const GV100_PMU_5C7: bool = true;
/// +563 and +43b: clear, so `_nv051947rm` asks the clock manager and does
/// not take the constant 540000 kHz.
pub const GV100_PMU_563: bool = false;
pub const GV100_PMU_43B: bool = false;
/// +9a2 (`pmu_unload::Inputs::pmu_9a2`): no function of the object stores it.
pub const GV100_PMU_9A2: bool = false;
/// +56c and +570: INIT is not expected as an event and PostLoad sends no
/// command of its own.
pub const GV100_PMU_56C: bool = false;
pub const GV100_PMU_570: bool = false;
/// The word +cb0 (`pmu_ls_start::Inputs::argument_cb0`): no function of the
/// PMU class stores it.
pub const GV100_PMU_CB0: u32 = 0;
/// +af8: with it set and an Lpwr child at Lpwr+11d8 whose byte +183 is
/// clear, PMU Load ends with the gating function PMU+aa8.
pub const GV100_PMU_AF8: bool = true;

/// `pmu_ls_start::Inputs::lpwr_gating` for the Lpwr object as its
/// constructor `_nv042751rm` leaves it
/// (`clock_gating_providers::GV100_OBJECT_22C8` on a GV100).
pub const fn lpwr_gating(pmu_af8: bool, lpwr: Option<&Object22c8>) -> bool {
    match lpwr {
        Some(Object22c8 {
            child_11d8: Some(child),
            ..
        }) => pmu_af8 && !child.byte_183,
        _ => false,
    }
}

/// Falcon byte +3ac of SEC2, FECS and GPCCS as the light-secure manager's
/// lookup `_nv043198rm` finds them (`pmu_fbq::Io::falcon_lookup`): clear, so
/// the bootstrap request asks for a reset.
pub const GV100_FALCON_3AC: bool = false;

/// The two words PMU Load takes from the image descriptor at Falcon+3e8.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BootWords {
    /// +60: written to the boot vector register (PMU+a90).
    pub boot_vector: u32,
    /// +c: written to the OS register 0x10a080.
    pub os_version: u32,
}

fn field(record: &[u8], offset: usize) -> Option<u32> {
    crate::le::get::u32(record, offset)
}

/// The boot words of a loader descriptor record as the container stores it.
/// The object keeps the record in the layout of version 4: a record whose
/// version word (+8) is below 4 lacks the word at +50, so its later fields
/// sit four bytes lower (`_nv028614rm`, as `lsf_entry::Loader::parse`). A
/// version 4 record with a non-zero +50 describes an image in several
/// parts, which is not reproduced.
pub fn boot_words(record: &[u8]) -> Option<BootWords> {
    let shift = if field(record, 8)? < 4 {
        4
    } else {
        if field(record, 0x50)? != 0 {
            return None;
        }
        0
    };
    Some(BootWords {
        boot_vector: field(record, 0x60 - shift)?,
        os_version: field(record, 0xc)?,
    })
}

/// The boot words of the GV100 PMU image: the descriptor record
/// `wpr_blob::gv100::PMU_LOADER`, decoded into `scratch`.
pub fn pmu_boot_words(
    pack: &Pack<'_>,
    scratch: &mut [u8],
    workspace: &mut Workspace,
) -> Option<BootWords> {
    let record = pack.descriptor(wpr_blob::gv100::PMU_LOADER)?;
    let bytes = record.header.decoded_size as usize;
    let output = scratch.get_mut(..bytes)?;
    firmware_unpack::unpack(
        record.header,
        record.stored,
        output,
        workspace,
        Limits {
            max_output: bytes,
            max_blocks: 4096,
            max_symbols: 1 << 24,
        },
    )
    .ok()?;
    boot_words(output)
}

#[cfg(test)]
#[path = "pmu_level_tests.rs"]
mod tests;
