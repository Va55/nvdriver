//! GV100 light-secure PMU start: the Load body of the PMU class (_nv051860rm).
//!
//! Scope: a GV100 whose PMU Falcon is managed by the light-secure manager
//! (Falcon+3a7 = 1, Falcon+3a4 = 0, Falcon+650 = 1), whose instance block and
//! surface live in framebuffer memory, first open (not a resume).  Other
//! configurations are refused before any register access.
//!
//! Original chain reproduced here, in order:
//!
//! * the GCX-conditional prefix: PMU+2f8 (_nv052412rm);
//! * the reset PMU+a58 (_nv052192rm) with argument 0 then 1, results ignored;
//! * _nv052253rm: the idle wait +48 (_nv052213rm), then the reset pair again
//!   with results checked;
//! * the surface mapping _nv052584rm (page size, mapping into the PMU address
//!   space, whose first use initialises the instance block and binds it:
//!   _nv052399rm -> _nv052304rm -> _nv052272rm, _nv052288rm, _nv052284rm),
//!   the CPU mapping and the store of the surface address at +0x10600;
//! * the buffer mapping _nv052321rm (results ignored);
//! * the transfer index writes PMU+278/+280 (_nv051924rm, _nv051927rm);
//! * the boot PMU vtable +3f0 (_nv051841rm): second bind, argument block
//!   (_nv051947rm, _nv051929rm, _nv052607rm), boot vector +a90, start +ad8
//!   (_nv052256rm), OS word;
//! * the gating function PMU+aa8 (_nv052188rm) when an Lpwr child exists.
//!
//! The outer `Err` is a provider failure; `Outcome::status` is the status the
//! original returns.
use nv_rs_abi::NvStatus;

pub const PMU_BASE: u32 = 0x10_a000;
/// Engine word the gating services receive for the PMU (PMU+a50 class word).
pub const PMU_ENGINE: u32 = 0xf3d7_2200;
pub const IRQSCLR: u32 = PMU_BASE + 0x004;
pub const IRQMSET: u32 = PMU_BASE + 0x010;
pub const IRQMCLR: u32 = PMU_BASE + 0x014;
pub const IRQDEST: u32 = PMU_BASE + 0x01c;
pub const MAILBOX0: u32 = PMU_BASE + 0x040;
pub const ITFEN: u32 = PMU_BASE + 0x048;
pub const IDLESTATE: u32 = PMU_BASE + 0x04c;
/// Written with zero at the end of the unbind.
pub const REG_10A050: u32 = PMU_BASE + 0x050;
pub const CTXACK: u32 = PMU_BASE + 0x058;
pub const OS: u32 = PMU_BASE + 0x080;
pub const DEBUG1: u32 = PMU_BASE + 0x090;
/// Bit 0: the unbind request.
pub const UNBIND_REQUEST: u32 = PMU_BASE + 0x0a4;
pub const BIND_STATE: u32 = PMU_BASE + 0x0dc;
pub const CPUCTL: u32 = PMU_BASE + 0x100;
pub const BOOTVEC: u32 = PMU_BASE + 0x104;
pub const HWCFG: u32 = PMU_BASE + 0x108;
pub const DMACTL: u32 = PMU_BASE + 0x10c;
pub const CPUCTL_ALIAS: u32 = PMU_BASE + 0x130;
pub const DMEMC: u32 = PMU_BASE + 0x1c0;
pub const DMEMD: u32 = PMU_BASE + 0x1c4;
pub const DMEM_BOUNDARY: u32 = PMU_BASE + 0x268;
pub const ENGINE_RESET: u32 = PMU_BASE + 0x3c0;
pub const ENGINE_RESET_STATUS: u32 = PMU_BASE + 0x3c4;
pub const INSTANCE: u32 = PMU_BASE + 0x480;
pub const BIND_DONE: u32 = PMU_BASE + 0xc0c;
pub const TRANSFER_INDEX: u32 = PMU_BASE + 0xe00;
/// Read by the GPU function at +7c0 before the engine reset.
pub const REG_1221FC: u32 = 0x12_21fc;
pub const BOOT0: u32 = 0;

pub const IRQMCLR_ALL: u32 = 0xffff;
pub const IRQDEST_VALUE: u32 = 0xff81_ff52;
pub const IRQMSET_VALUE: u32 = 0xf3;
pub const IRQ_CONTEXT_SWITCH: u32 = 8;
/// Gating table of the first family for the PMU: register, value while the
/// feature is recorded on, value when the feature state is 1.
pub const GATING_FIRST: [(u32, u32, u32); 3] = [
    (PMU_BASE + 0x134, 0x2_0008, 0x3_fffe),
    (PMU_BASE + 0xa74, 0, 0x7ffe),
    (PMU_BASE + 0xe74, 0, 0xf),
];
pub const GATING_SECOND: (u32, u32) = (PMU_BASE + 0xa70, 0x45);
pub const FEATURE_FIRST: u32 = 0x13;
pub const FEATURE_SECOND: u32 = 7;

pub const SCRUB_CHECK_LINE: u32 = 0x56;
pub const IDLE_CHECK_LINE: u32 = 0x16b;
pub const BIND_CHECK_LINE: u32 = 0x72;
pub const TIMEOUT: NvStatus = NvStatus(0x65);
pub const RESET_NOT_READY: NvStatus = NvStatus(0x1b);
pub const INVALID_STATE: NvStatus = NvStatus(0x40);
pub const NOT_SUPPORTED: NvStatus = NvStatus(0x56);

/// Offset inside the surface where its own framebuffer address is stored.
pub const SURFACE_ADDRESS_OFFSET: u64 = 0x1_0600;
/// Traced V100 surface: 0x207a00 bytes, allocation tag 0xe, 4 KiB pages,
/// mapped at PMU virtual address 0x4000000.
pub const SURFACE_TAG: u32 = 0xe;
pub const ARGUMENT_BYTES: usize = 0x30;
/// Transfer index selecting the PMU address space in a memory descriptor.
pub const DMA_INDEX_VIRTUAL: u32 = 1;
const AUTO_WRITE: u32 = 1 << 24;
const PROTECTED: u32 = 1 << 28;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Memory {
    Surface,
    Buffer,
    /// The surface of the PMU+e88 object (0x1f5b0 bytes, _nv052618rm) when
    /// it has memory of its own.
    Second,
}

pub trait Io {
    type Timeout;
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus>;
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus>;
    /// The GPU timeout record with the default interval and flags zero.
    fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus>;
    fn timeout_check(
        &mut self,
        timeout: &mut Self::Timeout,
        line: u32,
    ) -> Result<NvStatus, NvStatus>;
    fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus>;
    /// _nv031034rm(gpu, feature, engine).
    fn feature_state(&mut self, feature: u32, engine: u32) -> Result<u32, NvStatus>;
    /// _nv031133rm(gpu, feature, engine, on).
    fn record_feature(&mut self, feature: u32, engine: u32, on: bool) -> Result<(), NvStatus>;
    /// The function at +238 of the GPU+20c8 object.
    fn vbios_slot_238(&mut self, argument: u32) -> Result<u32, NvStatus>;
    /// The function at vtable +30 of the GCX child at +258.
    fn gcx_slot_30(&mut self) -> Result<NvStatus, NvStatus>;
    /// MemoryManager+358 for a mapping into the PMU address space.
    fn page_size(&mut self, memory: Memory) -> Result<NvStatus, NvStatus>;
    /// Map into the PMU address space; the virtual address on success.
    fn address_space_map(&mut self, memory: Memory) -> Result<Result<u64, NvStatus>, NvStatus>;
    /// Instance block initialisation for the PMU address space (_nv040832rm).
    fn instance_block_init(&mut self) -> Result<NvStatus, NvStatus>;
    /// KernelBus+4a8 with argument 1, then _nv039553rm.
    fn bus_flush(&mut self) -> Result<(), NvStatus>;
    /// CPU mapping of the whole surface and the store of its framebuffer
    /// address (two words) at `SURFACE_ADDRESS_OFFSET`; false when unmapped.
    fn surface_store_address(&mut self, address: u64) -> Result<bool, NvStatus>;
    /// ClockManager+198 for clock domain 0x13, in kHz.
    fn clock_frequency_khz(&mut self) -> Result<Result<u32, NvStatus>, NvStatus>;
    /// OBJFUSE+150: status and the byte it stores.
    fn fuse_slot_150(&mut self) -> Result<(NvStatus, bool), NvStatus>;
    /// PMU vtable +508 with argument 1 after an idle wait that expired.
    fn state_dump(&mut self) -> Result<(), NvStatus>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Inputs {
    /// Framebuffer address of the instance block (4 KiB, tag 0xe).
    pub instance_address: u64,
    pub surface_address: u64,
    pub surface_bytes: u32,
    /// The second mapping (0x19d0-byte buffer) exists.
    pub buffer: bool,
    /// Boot vector and OS word of the authenticated image descriptor.
    pub boot_vector: u32,
    pub os_version: u32,
    /// GPU+90c, GPU+916, GPU+6d59.
    pub gpu_90c: bool,
    pub gpu_916: bool,
    pub gpu_6d59: bool,
    /// PMU+cb0, the last argument word.
    pub argument_cb0: u32,
    /// A GCX object exists (prefix and GCX child call).
    pub gcx: bool,
    /// An Lpwr child at +11d8 exists with +183 clear: gating after the boot.
    pub lpwr_gating: bool,
    /// The PMU+e88 object has a surface of its own (its byte +78 is clear
    /// and its descriptor has a size): after the transfer index writes
    /// _nv052625rm maps it into the PMU address space (_nv052621rm,
    /// _nv052610rm). The traced V100 has one: 32 system-memory pages at PMU
    /// virtual 0x420a000 (BAR2 extract at BAR0 lines 147407-147416). The
    /// environment of the oracle harness has none, so this step has no
    /// original-instruction rows; the call order is read from the pseudocode
    /// of _nv051860rm.
    pub second_surface: bool,
    /// W107: write the stock-shape heap node D[0x3c] = 0x40 into DMEM while the falcon is
    /// still in reset, before the CPUCTL release (W105 proved live-window writes do not land).
    pub heap_seed: bool,
}

impl Inputs {
    /// The traced V100 (transcript lines 147278-147456).
    pub const fn traced_v100() -> Self {
        Self {
            instance_address: 0x7_fdf7_e000,
            surface_address: 0x7_fdb9_8000,
            surface_bytes: 0x20_7a00,
            buffer: true,
            boot_vector: 0x5e00,
            os_version: 0x249_8436,
            gpu_90c: false,
            gpu_916: false,
            gpu_6d59: false,
            argument_cb0: 0,
            gcx: true,
            lpwr_gating: true,
            second_surface: false,
            heap_seed: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Outcome {
    pub status: NvStatus,
    /// PMU+d30: the argument block as last built (zero until built).
    pub arguments: [u8; ARGUMENT_BYTES],
    /// The kernel-side object's state word (+80): 0, 1 once the boot began,
    /// 2 after the start.
    pub state: u32,
    /// W108: heap_seed observations (boundary, PORT_ERROR bits, read-back); zeros if not seeded.
    pub heap_seed_obs: [u32; 3],
}

/// The 48-byte argument block written to the end of DMEM.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Arguments {
    /// +0x00: clock domain 0x13 frequency in Hz (kHz value times 1000).
    pub cpu_frequency_hz: u32,
    /// +0x1c: address of the surface in the PMU address space.
    pub surface_address: u64,
    /// +0x24: transfer index << 29 | bytes.
    pub surface_params: u32,
    /// +0x28: flags.
    pub flags: u32,
    /// +0x2c: PMU+cb0.
    pub word_cb0: u32,
}

impl Arguments {
    pub fn to_bytes(self) -> [u8; ARGUMENT_BYTES] {
        let mut out = [0; ARGUMENT_BYTES];
        out[..4].copy_from_slice(&self.cpu_frequency_hz.to_le_bytes());
        out[0x1c..0x24].copy_from_slice(&self.surface_address.to_le_bytes());
        out[0x24..0x28].copy_from_slice(&self.surface_params.to_le_bytes());
        out[0x28..0x2c].copy_from_slice(&self.flags.to_le_bytes());
        out[0x2c..].copy_from_slice(&self.word_cb0.to_le_bytes());
        out
    }
}

/// _nv052192rm(gpu, object, false) for a light-secure Falcon.
fn reset_release<S: Io>(io: &mut S) -> Result<NvStatus, NvStatus> {
    if !io.read32(ENGINE_RESET)? & 1 != 0 {
        io.write32(IRQMCLR, IRQMCLR_ALL)?;
    }
    Ok(NvStatus::OK)
}

fn gating<S: Io>(io: &mut S) -> Result<(), NvStatus> {
    let first = io.feature_state(FEATURE_FIRST, PMU_ENGINE)? != 1;
    if first {
        io.record_feature(FEATURE_FIRST, PMU_ENGINE, true)?;
    }
    for (register, on, off) in GATING_FIRST {
        io.write32(register, if first { on } else { off })?;
    }
    let second = io.feature_state(FEATURE_SECOND, PMU_ENGINE)? != 1;
    io.record_feature(FEATURE_SECOND, PMU_ENGINE, second)?;
    io.write32(GATING_SECOND.0, if second { GATING_SECOND.1 } else { 0 })
}

/// Falcon+1a0 (_nv028785rm): mailbox rewrite and the memory scrub wait.
fn scrub_wait<S: Io>(io: &mut S) -> Result<NvStatus, NvStatus> {
    io.gpu_section(true)?;
    let mailbox = io.read32(MAILBOX0)?;
    io.write32(MAILBOX0, mailbox)?;
    let mut timeout = io.timeout_start()?;
    let status = loop {
        if io.read32(DMACTL)? & 6 == 0 {
            break NvStatus::OK;
        }
        let status = io.timeout_check(&mut timeout, SCRUB_CHECK_LINE)?;
        if status == TIMEOUT {
            break if io.read32(DMACTL)? & 6 == 0 {
                NvStatus::OK
            } else {
                TIMEOUT
            };
        }
        if status != NvStatus::OK {
            break status;
        }
    };
    io.gpu_section(false)?;
    Ok(status)
}

/// PMU+a48 (_nv052213rm).
fn idle_wait<S: Io>(io: &mut S) -> Result<NvStatus, NvStatus> {
    let mut timeout = io.timeout_start()?;
    let mut last = NvStatus::OK;
    loop {
        let value = io.read32(IDLESTATE)?;
        if (value >> 1) & 0x7fff == 0 && value & 1 == 0 {
            return Ok(NvStatus::OK);
        }
        if last == TIMEOUT {
            io.state_dump()?;
            return Ok(TIMEOUT);
        }
        last = io.timeout_check(&mut timeout, IDLE_CHECK_LINE)?;
    }
}

/// _nv052192rm(gpu, object, true).
fn reset_engine<S: Io>(io: &mut S) -> Result<NvStatus, NvStatus> {
    io.read32(REG_1221FC)?;
    if io.read32(ENGINE_RESET_STATUS)? >> 4 & 1 == 0 {
        return Ok(RESET_NOT_READY);
    }
    io.write32(ENGINE_RESET, 0)?;
    for _ in 0..10 {
        io.read32(ENGINE_RESET)?;
    }
    let status = scrub_wait(io)?;
    if status != NvStatus::OK {
        return Ok(status);
    }
    gating(io)?;
    let status = idle_wait(io)?;
    if status != NvStatus::OK {
        return Ok(status);
    }
    io.read32(BOOT0)?;
    io.write32(IRQMCLR, IRQMCLR_ALL)?;
    io.write32(IRQDEST, IRQDEST_VALUE)?;
    io.write32(IRQMSET, IRQMSET_VALUE)?;
    Ok(NvStatus::OK)
}

/// The instance word of a framebuffer instance block.
pub const fn instance_word(address: u64) -> u32 {
    ((address >> 12) as u32 & 0x0fff_ffff) | 0x4000_0000
}

/// The address-space object's function at +58 (_nv052288rm) with its body
/// at +60 (_nv052284rm), for a GPU without GPU+998: the wait for the bind
/// state machine unless Falcon+3af is set, then, with Falcon+650 == 1, the
/// context-switch interrupt cleared (PMU+ac0 _nv052215rm).
fn bind_wait<S: Io>(io: &mut S, falcon_3af: bool, mode: u32) -> Result<NvStatus, NvStatus> {
    let mut status = NvStatus::OK;
    if !falcon_3af && io.read32(BIND_DONE)? & 1 == 0 {
        let mut timeout = io.timeout_start()?;
        loop {
            let value = io.read32(BIND_STATE)?;
            match value >> 12 & 7 {
                2 => io.write32(CTXACK, 1)?,
                5 => io.write32(CTXACK, 2)?,
                _ => {}
            }
            if value & 2 != 0 {
                status = NvStatus::OK;
                break;
            }
            if status != NvStatus::OK {
                break;
            }
            status = io.timeout_check(&mut timeout, BIND_CHECK_LINE)?;
        }
    }
    if mode == 1 {
        io.write32(IRQSCLR, IRQ_CONTEXT_SWITCH)?;
    }
    Ok(status)
}

/// _nv052272rm with _nv052277rm, _nv052288rm and _nv052284rm.
fn bind<S: Io>(io: &mut S, inputs: &Inputs) -> Result<NvStatus, NvStatus> {
    let value = io.read32(ITFEN)?;
    io.write32(ITFEN, value | 1)?;
    let value = io.read32(DEBUG1)?;
    io.write32(DEBUG1, value | 0x1_0000)?;
    io.write32(INSTANCE, instance_word(inputs.instance_address))?;
    bind_wait(io, false, 1)
}

/// What the unbind reads besides registers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UnbindInputs {
    pub gpu_917: bool,
    /// The 16-bit word GPU+918 (bytes +918 and +919).
    pub gpu_918: u16,
    pub gpu_926: bool,
    /// Falcon+3af (cleared by the class's Unload).
    pub falcon_3af: bool,
    /// Falcon+650: 1 on a GV100; 2 and 3 make the function do nothing.
    pub mode: u32,
}

/// The address-space object's function at +48 (_nv052303rm), which the
/// page-level walker's root update calls when the last mapping of the PMU
/// address space is removed (`pmu_bar2::Io::unbind`): bit 0 of 0x10a0a4 is
/// set; unless a GPU byte says the GPU is lost or in reset, the bind wait
/// follows, and a status other than zero from it is the result; otherwise
/// 0x10a050 is written with zero.
///
/// Not reproduced (the callers refuse them): GPU+4de4 with the space
/// object's byte +80 (a write of 0x10a054 first; the byte is clear on a
/// GV100) and GPU+998 (calls around the wait).
///
/// Compared with 69 rows of original instructions
/// (`tools/check_gpu_pmu_unbind_binary.py`). The transcript holds no unload.
pub fn unbind<S: Io>(io: &mut S, inputs: &UnbindInputs) -> Result<NvStatus, NvStatus> {
    if inputs.mode.wrapping_sub(2) < 2 {
        return Ok(NvStatus::OK);
    }
    let value = io.read32(UNBIND_REQUEST)?;
    io.write32(UNBIND_REQUEST, value | 1)?;
    if !inputs.gpu_917 && inputs.gpu_918 == 0 && !inputs.gpu_926 {
        let status = bind_wait(io, inputs.falcon_3af, inputs.mode)?;
        if status != NvStatus::OK {
            return Ok(status);
        }
    }
    io.write32(REG_10A050, 0)?;
    Ok(NvStatus::OK)
}

/// (HWCFG >> 1) & 0x1ff00: PMU+a50 (_nv052190rm).
pub const fn dmem_bytes(hwcfg: u32) -> u32 {
    hwcfg >> 1 & 0x1_ff00
}

/// The DMEM port write Falcon+1e0 as the argument writer uses it.
fn write_arguments<S: Io>(
    io: &mut S,
    offset: u32,
    bytes: &[u8; ARGUMENT_BYTES],
) -> Result<(), NvStatus> {
    let boundary = io.read32(DMEM_BOUNDARY)? << 8;
    let protected = offset.wrapping_add(ARGUMENT_BYTES as u32) > boundary;
    let mode = if protected { PROTECTED } else { 0 };
    io.write32(DMEMC, (offset & 0xffff) | AUTO_WRITE | mode)?;
    for word in bytes.as_chunks::<4>().0 {
        io.write32(DMEMD, u32::from_le_bytes(*word))?;
        if protected {
            io.read32(DMEMC)?;
        }
    }
    Ok(())
}

struct Run {
    arguments: [u8; ARGUMENT_BYTES],
    state: u32,
    surface_va: u64,
    /// W108: heap_seed observations - boundary, PORT_ERROR bits, pre-release read-back.
    heap_seed_obs: [u32; 3],
}

fn boot<S: Io>(io: &mut S, inputs: &Inputs, run: &mut Run) -> Result<NvStatus, NvStatus> {
    io.read32(HWCFG)?;
    run.state = 1;
    let status = bind(io, inputs)?;
    if status != NvStatus::OK {
        return Ok(status);
    }
    // _nv051947rm.
    let frequency = match io.clock_frequency_khz()? {
        Ok(value) if value != 0 => value,
        _ => return Ok(INVALID_STATE),
    };
    let mut arguments = Arguments {
        cpu_frequency_hz: frequency.wrapping_mul(1000),
        surface_address: 0,
        surface_params: 0,
        flags: 0,
        word_cb0: inputs.argument_cb0,
    };
    if inputs.gpu_6d59 {
        arguments.flags |= 0x20;
    }
    if inputs.gpu_90c {
        arguments.flags |= 1;
    }
    run.arguments = arguments.to_bytes();
    let (status, fused) = io.fuse_slot_150()?;
    if status == NvStatus::OK && fused {
        arguments.flags |= 4;
    }
    if inputs.gpu_916 {
        arguments.flags |= 8;
    }
    run.arguments = arguments.to_bytes();
    if status != NvStatus::OK && status != NOT_SUPPORTED {
        return Ok(status);
    }
    // _nv051929rm with _nv052607rm.
    let bytes = dmem_bytes(io.read32(HWCFG)?);
    arguments.surface_address = run.surface_va;
    arguments.surface_params = DMA_INDEX_VIRTUAL << 29 | inputs.surface_bytes;
    run.arguments = arguments.to_bytes();
    write_arguments(
        io,
        bytes.wrapping_sub(ARGUMENT_BYTES as u32),
        &run.arguments,
    )?;
    io.write32(BOOTVEC, inputs.boot_vector)?;
    if inputs.heap_seed {
        // W108: seed D[0x3c] = 0x40 through the SAME protocol both proven DMEM writers use
        // (pmu_dmem::write_dmem / falcon_ls_start::dmem_write): index = addr | AUTO_WRITE(bit 24),
        // plus PROTECTED(bit 28) when boundary <= addr, then DATA write and a PORT_ERROR check.
        // W96/W105/W107 omitted the protected handling and were silently dropped; reads never
        // needed it, which is why the dump path works. Done before CPUCTL release; the halt dump
        // (code 0x4c47_075f = D[0x3c]) is the final arbiter of persistence.
        let boundary = io.read32(PMU_BASE + 0x268)? << 8;
        run.heap_seed_obs[0] = boundary;
        let protected = boundary <= 0x003c;
        let mut control = 0x003c | (1 << 24);
        if protected {
            control |= 1 << 28;
        }
        let _ = io.write32(PMU_BASE + 0x1c0, control);
        let _ = io.write32(PMU_BASE + 0x1c4, 0x0040);
        let port = io.read32(PMU_BASE + 0x1c0)?;
        run.heap_seed_obs[1] = port & 0xe000_0000;
        let _ = io.write32(PMU_BASE + 0x1c0, 0x003c | (u32::from(protected) << 28));
        run.heap_seed_obs[2] = io.read32(PMU_BASE + 0x1c4)?;
    }
    let value = io.read32(CPUCTL)?;
    io.write32(CPUCTL, value | 2)?;
    let value = io.read32(CPUCTL_ALIAS)?;
    io.write32(CPUCTL_ALIAS, value | 2)?;
    io.write32(OS, inputs.os_version)?;
    run.state = 2;
    Ok(NvStatus::OK)
}

fn body<S: Io>(io: &mut S, inputs: &Inputs, run: &mut Run) -> Result<NvStatus, NvStatus> {
    if inputs.gcx {
        // PMU+2f8 (_nv052412rm): scratch register 6, then CPUCTL. A halted
        // PMU returns at once whatever the scratch word holds. The branch
        // into PMU+2f0 (a PMU that is not halted while field 15:12 of the
        // word is 1) is reproduced in `acr_load::pmu_slot_2f0`, where OBJACR
        // Load reaches it before this Load; here it is refused.
        let word = io.vbios_slot_238(6)?;
        let halted = io.read32(CPUCTL)? >> 4 & 1 != 0;
        if !halted && word >> 12 & 0xf == 1 {
            return Err(NOT_SUPPORTED);
        }
    }
    reset_release(io)?;
    reset_engine(io)?;
    // _nv052253rm.
    idle_wait(io)?;
    let status = reset_release(io)?;
    if status != NvStatus::OK {
        return Ok(status);
    }
    let status = reset_engine(io)?;
    if status != NvStatus::OK {
        return Ok(status);
    }
    if inputs.gcx {
        let status = io.gcx_slot_30()?;
        if status != NvStatus::OK {
            return Ok(status);
        }
    }
    // _nv052584rm.
    let status = io.page_size(Memory::Surface)?;
    if status != NvStatus::OK {
        return Ok(status);
    }
    run.surface_va = match io.address_space_map(Memory::Surface)? {
        Ok(address) => address,
        Err(status) => return Ok(status),
    };
    // First use of the address space: _nv052399rm(gpu, pmu, space, 1).
    let status = io.instance_block_init()?;
    if status != NvStatus::OK {
        return Ok(status);
    }
    io.bus_flush()?;
    let status = bind(io, inputs)?;
    if status != NvStatus::OK {
        return Ok(status);
    }
    if !io.surface_store_address(inputs.surface_address)? {
        return Ok(INVALID_STATE);
    }
    // _nv052321rm: neither result changes the Load status.
    if inputs.buffer && io.page_size(Memory::Buffer)? == NvStatus::OK {
        let _ = io.address_space_map(Memory::Buffer)?;
    }
    // Transfer indices: framebuffer physical, virtual, and the three
    // system-memory forms.
    for (index, value) in [4, 0, 4, 5, 6].into_iter().enumerate() {
        io.write32(TRANSFER_INDEX + 4 * index as u32, value)?;
    }
    if inputs.second_surface {
        // _nv052625rm(gpu, PMU+e88, …, true) -> _nv052610rm.
        let status = io.page_size(Memory::Second)?;
        if status != NvStatus::OK {
            return Ok(status);
        }
        if let Err(status) = io.address_space_map(Memory::Second)? {
            return Ok(status);
        }
    }
    let status = boot(io, inputs, run)?;
    if status != NvStatus::OK {
        return Ok(status);
    }
    if inputs.lpwr_gating {
        gating(io)?;
    }
    Ok(NvStatus::OK)
}

/// The Load body for the supported configuration.
pub fn load<S: Io>(io: &mut S, inputs: &Inputs) -> Result<Outcome, NvStatus> {
    if inputs.surface_bytes >= 0x2000_0000 || inputs.instance_address & 0xfff != 0 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let mut run = Run {
        arguments: [0; ARGUMENT_BYTES],
        state: 0,
        surface_va: 0,
        heap_seed_obs: [0; 3],
    };
    let status = body(io, inputs, &mut run)?;
    Ok(Outcome {
        status,
        arguments: run.arguments,
        state: run.state,
        heap_seed_obs: run.heap_seed_obs,
    })
}

#[cfg(test)]
#[path = "pmu_ls_start_tests.rs"]
mod tests;
