//! GV100 OBJBUS stage bodies: ConstructEngine _nv018445rm, StatePreInitLocked
//! _nv018656rm, StateInitLocked _nv018653rm, StateLoad _nv018654rm with the
//! GV100 functions at OBJBUS+188 (_nv018574rm) and OBJBUS+220 (_nv018640rm),
//! and StatePostLoad _nv018655rm.
use super::bringup::ExecutedStatus;
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// First argument of the _nv047869rm calls made by the HAL functions and by
/// StateInitLocked.
pub const LOG_MODULE: u32 = 0x0eea_b3cf;
/// First argument of the _nv047869rm calls made by the StateLoad class body.
pub const LOAD_LOG_MODULE: u32 = 0x0ead_76d4;
/// Status returned by StateInitLocked when GPU+4dd8 is above 2.
pub const INVALID_STATE: NvStatus = NvStatus(0x40);
/// Value _nv018545rm (OBJBUS+358) stores in OBJBUS+668.
pub const INTERRUPT_MASK_AT_CONSTRUCT: u32 = 0x8c00_01f0;
/// Bits _nv018468rm (OBJBUS+370) adds to OBJBUS+668.
pub const INTERRUPT_MASK_AT_LOAD: u32 = 0xe;
/// Argument of _nv030976rm and of the function at GPU+5c8.
pub const REGION: u32 = 0x1000;

pub const BUS_INTR_0: u32 = 0x1100;
pub const BUS_INTR_EN_0: u32 = 0x1140;
pub const BUS_1538: u32 = 0x1538;
pub const BUS_1538_VALUE: u32 = 0x8000_4fec;
pub const BUS_1900: u32 = 0x1900;
pub const BUS_1920: u32 = 0x1920;
pub const TIMEOUT: u32 = 0x9080;
pub const TIMEOUT_ADDRESS: u32 = 0x9084;
pub const TIMEOUT_DETAIL: u32 = 0x9088;
pub const RECEIVE_88714: u32 = 0x8_8714;
pub const BAR2_BLOCK: u32 = 0x24_a070;

/// OBJBUS and GPU fields read and written by these bodies, named by original
/// offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State {
    /// OBJBUS+460: with word 4384 of the GPU+1ec0 object equal to 7, StateLoad
    /// writes register 1538. The GV100 property binder stores 0.
    pub bus_460: u8,
    /// OBJBUS+461: with a non-zero _nv036619rm result, StateLoad writes
    /// register 1538. The GV100 property binder stores 0.
    pub bus_461: u8,
    /// OBJBUS+467: cleared when RmDisableFastFlush equals 1.
    pub bus_467: u8,
    /// OBJBUS+469: RmXalEpEgressForward is non-zero, when present.
    pub bus_469: u8,
    /// OBJBUS+5e4: the RmFbhubRelaxedOrderingOverride value.
    pub bus_5e4: u32,
    /// OBJBUS+5e8: RmFbhubRelaxedOrderingOverride was read.
    pub bus_5e8: u8,
    /// OBJBUS+5f0: StateLoad binds the instance block described at OBJBUS+5f8.
    pub bus_5f0: u8,
    /// OBJBUS+664: bits 4:0 of register 22438.
    pub bus_664: u32,
    /// OBJBUS+668: the value written to register 1140.
    pub bus_668: u32,
    /// GPU+4dd8: number of GPU+598 calls made by StateInitLocked.
    pub gpu_4dd8: u32,
    /// Word 4384 of the GPU+1ec0 object, which the original reads without a
    /// null check and only when OBJBUS+460 is non-zero.
    pub gpu_1ec0_4384: u32,
}

pub trait Diagnostics {
    /// _nv047869rm(module, location).
    fn log(&mut self, module: u32, location: u32) -> Result<(), NvStatus>;
    /// _nv047869rm(module, location, status).
    fn log_status(&mut self, module: u32, location: u32, status: NvStatus) -> Result<(), NvStatus>;
    /// _nv047869rm(module, location, address, detail, bit0).
    fn log_bus_timeout(
        &mut self,
        module: u32,
        location: u32,
        address: u32,
        detail: u32,
        bit0: u32,
    ) -> Result<(), NvStatus>;
    /// _nv046745rm(line).
    fn assert_failed(&mut self, line: u32) -> Result<(), NvStatus>;
    /// _nv046747rm(status, line).
    fn nv046747(&mut self, status: NvStatus, line: u32) -> Result<(), NvStatus>;
    /// _nv046752rm(level, status, line).
    fn nv046752(&mut self, level: u32, status: NvStatus, line: u32) -> Result<(), NvStatus>;
}

pub trait ConstructServices {
    /// _nv049786rm(GPU, "RmDisableFastFlush"): the executed status and, on
    /// success, the value. The two reads below have the same shape.
    fn disable_fast_flush(&mut self) -> Result<Result<u32, NvStatus>, NvStatus>;
    /// _nv049786rm(GPU, "RmXalEpEgressForward").
    fn xal_ep_egress_forward(&mut self) -> Result<Result<u32, NvStatus>, NvStatus>;
    /// _nv049786rm(GPU, "RmFbhubRelaxedOrderingOverride"). The original passes
    /// OBJBUS+5e4 as the destination.
    fn fbhub_relaxed_ordering_override(&mut self) -> Result<Result<u32, NvStatus>, NvStatus>;
}

/// _nv018445rm. _nv018446rm calls the GV100 function at OBJBUS+358,
/// _nv018545rm, which stores OBJBUS+668, and returns success; the executed
/// status is therefore always success.
pub fn construct_engine<S: ConstructServices>(
    services: &mut S,
    mut state: State,
) -> Result<(State, NvStatus), NvStatus> {
    state.bus_668 = INTERRUPT_MASK_AT_CONSTRUCT;
    if state.bus_467 != 0 && services.disable_fast_flush()? == Ok(1) {
        state.bus_467 = 0;
    }
    if let Ok(value) = services.xal_ep_egress_forward()? {
        state.bus_469 = u8::from(value != 0);
    }
    match services.fbhub_relaxed_ordering_override()? {
        Ok(value) => {
            state.bus_5e4 = value;
            state.bus_5e8 = 1;
        }
        Err(_) => state.bus_5e8 = 0,
    }
    Ok((state, NvStatus::OK))
}

pub trait PreInitServices: RegisterIo {
    /// Function at offset 168 of the GPU+1f80 object, called with (GPU,
    /// object, 0). The original ignores its result.
    fn gpu_1f80_slot_168(&mut self, argument: u32) -> Result<ExecutedStatus, NvStatus>;
    /// Whether the GPU+1fb8 object exists.
    fn gpu_1fb8_present(&mut self) -> Result<bool, NvStatus>;
    /// _nv034073rm(GPU, GPU+1fb8, a, b, c, d). The original ignores its
    /// result.
    fn nv034073(&mut self, a: u32, b: u32, c: u32, d: u32) -> Result<ExecutedStatus, NvStatus>;
}

/// _nv018656rm with the GV100 function at OBJBUS+300, _nv018541rm. The
/// executed status is always success.
pub fn pre_init_locked<S: PreInitServices>(
    services: &mut S,
    mut state: State,
) -> Result<(State, NvStatus), NvStatus> {
    services.gpu_1f80_slot_168(0)?;
    // _nv018541rm reads 120070 and discards the value.
    services.read32(0x12_0070)?;
    let a = services.read32(0x12_0078)? & 0x1f;
    let b = services.read32(0x2_2430)? & 0x1f;
    state.bus_664 = services.read32(0x2_2438)? & 0x1f;
    let c = services.read32(0x2_2434)? & 0x1f;
    if services.gpu_1fb8_present()? {
        services.nv034073(a, b, c, b * c)?;
    }
    Ok((state, NvStatus::OK))
}

pub trait InitServices: Diagnostics {
    /// Function at GPU+598 (GV100: _nv030482rm), called with (GPU,
    /// OBJBUS+470+index*30, index); it owns that 48-byte record.
    fn gpu_slot_598(&mut self, index: u32) -> Result<ExecutedStatus, NvStatus>;
}

/// _nv018653rm. A failed GPU+598 call is logged and does not change the
/// status.
pub fn init_locked<S: InitServices>(services: &mut S, state: State) -> Result<NvStatus, NvStatus> {
    if state.gpu_4dd8 > 2 {
        services.log(LOG_MODULE, 0xfe_0000)?;
        services.assert_failed(0xfe)?;
        return Ok(INVALID_STATE);
    }
    for index in 0..state.gpu_4dd8 {
        if services.gpu_slot_598(index)?.status() != NvStatus::OK {
            services.log(LOG_MODULE, 0x104_0000)?;
        }
    }
    Ok(NvStatus::OK)
}

pub trait LoadServices: RegisterIo + Diagnostics {
    /// _nv030976rm(GPU, region). The original ignores its result.
    fn nv030976(&mut self, region: u32) -> Result<ExecutedStatus, NvStatus>;
    /// Function at GPU+5c8 (GV100: _nv030977rm), called with (GPU, region).
    /// The original ignores its result.
    fn gpu_slot_5c8(&mut self, region: u32) -> Result<ExecutedStatus, NvStatus>;
    /// Function at offset 4e8 of the GPU+1f80 object, called with (GPU,
    /// object): the executed status.
    fn gpu_1f80_slot_4e8(&mut self) -> Result<ExecutedStatus, NvStatus>;
    /// _nv043721rm(OBJBUS+5f8, 1, 0): address of the instance block. The
    /// owned descriptor is the one `crate::mmu::bar2` plans.
    fn bar2_instance_address(&mut self) -> Result<u64, NvStatus>;
    /// _nv040815rm(GPU+1f90, OBJBUS+5f8): low result byte, the aperture code
    /// `crate::mmu::bar2::encode_bind` derives for register 1714.
    fn bar2_instance_aperture(&mut self) -> Result<u8, NvStatus>;
    /// _nv039553rm(GPU, GPU+1f80), the system-memory flush whose leaf
    /// operations are `crate::mmu::rm_tlb`. The original ignores its result.
    fn nv039553(&mut self) -> Result<ExecutedStatus, NvStatus>;
    /// _nv036619rm(): the low result byte is non-zero.
    fn nv036619(&mut self) -> Result<bool, NvStatus>;
    /// Whether the GPU+22c8 object exists and its pointer at 11d8 is set.
    fn gpu_22c8_11d8_present(&mut self) -> Result<bool, NvStatus>;
    /// _nv019282rm(GPU, object at 11d8, id, &byte): the byte as it leaves it.
    /// The original ignores its result.
    fn nv019282(&mut self, id: u32, byte: u8) -> Result<u8, NvStatus>;
    /// _nv019141rm(GPU, object at 11d8, id, &byte): the byte as it leaves it.
    /// The original ignores its result.
    fn nv019141(&mut self, id: u32, byte: u8) -> Result<u8, NvStatus>;
}

/// _nv018574rm, the GV100 function at OBJBUS+188. `flags` is the third
/// argument of StateLoad, passed through unchanged.
pub fn load_slot_188<S: LoadServices>(
    services: &mut S,
    state: State,
    flags: u32,
) -> Result<NvStatus, NvStatus> {
    services.write32(BUS_INTR_EN_0, state.bus_668)?;
    services.nv030976(REGION)?;
    services.gpu_slot_5c8(REGION)?;
    if flags & 1 != 0 {
        let status = services.gpu_1f80_slot_4e8()?.status();
        if status != NvStatus::OK {
            services.log_status(LOG_MODULE, 0x9ac_1000, status)?;
            services.nv046747(status, 0x9ac)?;
            return Ok(status);
        }
    }
    if state.bus_5f0 != 0 {
        let address = services.bar2_instance_address()?;
        let aperture = services.bar2_instance_aperture()?;
        // _nv018683rm, the GV100 function at OBJBUS+1a8, called with
        // (address >> 12, 1, aperture, 0).
        let value = 0x8000_0000
            | (u32::from(aperture) << 28) & 0x3000_0000
            | (address >> 12) as u32 & 0x0fff_ffff;
        services.write32(BAR2_BLOCK, value)?;
        services.nv039553()?;
        services.nv039553()?;
    }
    for offset in (BUS_1900..BUS_1920).step_by(4) {
        services.write32(offset, 0)?;
    }
    if state.bus_460 != 0 && state.gpu_1ec0_4384 == 7 {
        services.write32(BUS_1538, BUS_1538_VALUE)?;
    }
    if services.nv036619()? && state.bus_461 != 0 {
        services.write32(BUS_1538, BUS_1538_VALUE)?;
    }
    Ok(NvStatus::OK)
}

/// Shared prefix of OBJBUS+220 (_nv018640rm) through OBJBUS+370.
fn enable_bus_interrupts<S: RegisterIo + Diagnostics>(
    services: &mut S,
    mask: &mut u32,
) -> Result<(), NvStatus> {
    if services.read32(BUS_INTR_0)? & 8 != 0 {
        let address = services.read32(TIMEOUT_ADDRESS)?;
        let detail = services.read32(TIMEOUT_DETAIL)?;
        services.log(LOG_MODULE, 0x2be_0000)?;
        // _nv018450rm keeps bits 23:2 of the address.
        services.log_bus_timeout(
            LOG_MODULE,
            0x2c0_1110,
            address & 0xff_fffc,
            detail,
            address & 1,
        )?;
        let pending = services.read32(BUS_INTR_0)?;
        services.write32(BUS_INTR_0, pending | 8)?;
    }
    // _nv018468rm.
    *mask |= INTERRUPT_MASK_AT_LOAD;
    services.write32(BUS_INTR_EN_0, *mask)
}

/// GM107 OBJBUS+220 (_nv018640rm), called before and after host VBIOS POST.
///
/// On error, the software interrupt mask and hardware state may differ and
/// the window writes may be incomplete. The caller must recover a known bus
/// state before continuing POST.
pub fn gm107_reset_devinit_bus<S: RegisterIo + Diagnostics>(
    services: &mut S,
    bus_668: &mut u32,
) -> Result<(), NvStatus> {
    enable_bus_interrupts(services, bus_668)?;
    // OBJBUS+230 (_nv018642rm) returns immediately. OBJBUS+228 is _nv018637rm.
    for (register, window) in [
        (0x12_2318, 0x1000),
        (0x12_2310, 0x800),
        (0x12_23b0, 0xfff),
        (0x12_2348, 0x200),
        (0x12_2358, 0x2880),
    ] {
        let value = services.read32(register)?;
        services.write32(register, value & 0xfffc_0000 | window)?;
    }
    Ok(())
}

const GP104_BUS_WINDOWS: [u32; 2] = [0x12_2310, 0x12_232c];

/// A fresh PCI owner cannot tell from POST whether the previous owner's
/// OBJBUS+220 and GPU+788 writes finished. Check their register effects.
pub fn gp104_devinit_bus_ready(io: &mut impl RegisterIo) -> Result<bool, NvStatus> {
    let interrupts = INTERRUPT_MASK_AT_CONSTRUCT | INTERRUPT_MASK_AT_LOAD;
    let mut ready = true;
    for (reg, mask, expected) in [
        (BUS_INTR_EN_0, interrupts, interrupts),
        (GP104_BUS_WINDOWS[0], 0x3_ffff, 0x800),
        (GP104_BUS_WINDOWS[1], 0x3_ffff, 0x800),
        (BUS_INTR_0, 0xe, 0),
        (TIMEOUT_ADDRESS, u32::MAX, 0),
    ] {
        let value = io.read32(reg)?;
        if super::bar0_poll::is_pri_fault_word(value) {
            return Err(INVALID_STATE);
        }
        ready &= value & mask == expected;
    }
    Ok(ready)
}

/// GP104 OBJBUS+220 and GPU+788 on the single-GPU return from _nv000283rm.
pub fn gp104_finish_devinit<S: RegisterIo + Diagnostics>(
    services: &mut S,
    bus_668: &mut u32,
    mut log_fault: impl FnMut(u32, u32, u32),
) -> Result<(), NvStatus> {
    enable_bus_interrupts(services, bus_668)?;
    // OBJBUS+230 (_nv018642rm) returns immediately. OBJBUS+228 is _nv018638rm.
    for register in GP104_BUS_WINDOWS {
        let value = services.read32(register)?;
        services.write32(register, value & 0xfffc_0000 | 0x800)?;
    }
    // GPU+788 (_nv031065rm) reads all three words even if no interrupt is pending.
    let pending = services.read32(BUS_INTR_0)?;
    let address = services.read32(TIMEOUT_ADDRESS)?;
    let detail = services.read32(0x908c)?;
    if pending & 0xe != 0 && address & 1 != 0 && detail & 0xbadf_5100 == 0xbadf_5100 {
        let location = if address & 2 == 0 {
            0xd5_1100
        } else {
            0xcf_1100
        };
        log_fault(location, address & 0xff_fffc, detail);
    }
    services.write32(BUS_INTR_0, 0xe)?;
    services.write32(TIMEOUT_ADDRESS, 0)
}

/// _nv018640rm, the GV100 function at OBJBUS+220, with the functions it calls
/// at OBJBUS+210 (_nv018450rm), 370 (_nv018468rm), 230 (_nv018641rm) and 228
/// (_nv018636rm, which returns success).
pub fn load_slot_220<S: LoadServices>(
    services: &mut S,
    mut state: State,
) -> Result<(State, NvStatus), NvStatus> {
    enable_bus_interrupts(services, &mut state.bus_668)?;
    // _nv018641rm.
    let timeout = services.read32(TIMEOUT)?;
    if timeout & 0x00ff_e000 == 0 {
        services.write32(TIMEOUT, timeout & 0xff00_0000 | 0x2000)?;
    }
    let receive = services.read32(RECEIVE_88714)?;
    let duration = ((receive >> 4 & 0x7f) + 0x80) << (receive & 0xf);
    if duration <= 0x45_ffff && receive & 0x800 != 0 {
        services.write32(RECEIVE_88714, receive & 0xffff_f80f | 0xcf)?;
    }
    Ok((state, NvStatus::OK))
}

/// _nv018654rm. The GV100 function at OBJBUS+458, _nv018539rm, is empty.
pub fn load<S: LoadServices>(
    services: &mut S,
    state: State,
    flags: u32,
) -> Result<(State, NvStatus), NvStatus> {
    let status = load_slot_188(services, state, flags)?;
    if status != NvStatus::OK {
        services.log_status(LOAD_LOG_MODULE, 0x5f_1000, status)?;
        services.nv046752(4, status, 0x5f)?;
        return Ok((state, status));
    }
    if services.gpu_22c8_11d8_present()? {
        let byte = services.nv019282(0x1b, 0)?;
        let byte = services.nv019141(0x1b, byte)?;
        let byte = services.nv019282(0x44, byte)?;
        services.nv019141(0x2f, byte)?;
    }
    let (state, status) = load_slot_220(services, state)?;
    if status != NvStatus::OK {
        services.log_status(LOAD_LOG_MODULE, 0x64_1000, status)?;
        services.nv046752(4, status, 0x64)?;
    }
    Ok((state, status))
}

/// _nv018655rm: _nv045390rm returns 0, so _nv045461rm is not called, and the
/// GV100 function at OBJBUS+308, _nv018459rm, is empty.
pub const fn post_load() -> NvStatus {
    NvStatus::OK
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::{collections::BTreeMap, format, string::String, vec::Vec};

    const FILL: State = State {
        bus_460: 0,
        bus_461: 0,
        bus_467: 0x77,
        bus_469: 0x77,
        bus_5e4: 0x7777_7777,
        bus_5e8: 0x77,
        bus_5f0: 0,
        bus_664: 0x7777_7777,
        bus_668: 0x7777_7777,
        gpu_4dd8: 0,
        gpu_1ec0_4384: 0,
    };
    const ABSENT: Result<u32, NvStatus> = Err(NvStatus(0x57));

    struct Model {
        reads: BTreeMap<u32, Vec<u32>>,
        fast_flush: Result<u32, NvStatus>,
        egress: Result<u32, NvStatus>,
        fbhub: Result<u32, NvStatus>,
        gpu_1fb8: bool,
        slot_598: [u32; 2],
        slot_4e8: u32,
        address: u64,
        aperture: u8,
        vgx: bool,
        child: bool,
        unavailable: bool,
        trace: Vec<String>,
    }
    impl Default for Model {
        fn default() -> Self {
            Self {
                reads: BTreeMap::new(),
                fast_flush: ABSENT,
                egress: ABSENT,
                fbhub: ABSENT,
                gpu_1fb8: false,
                slot_598: [0; 2],
                slot_4e8: 0,
                address: 0,
                aperture: 0,
                vgx: false,
                child: false,
                unavailable: false,
                trace: Vec::new(),
            }
        }
    }
    impl Model {
        fn from_register_trace(trace: &str) -> Self {
            let reads: Vec<_> = trace
                .split_whitespace()
                .filter_map(|op| op.strip_prefix("r:"))
                .map(|op| {
                    let (reg, value) = op.split_once(':').unwrap();
                    (
                        u32::from_str_radix(reg, 16).unwrap(),
                        u32::from_str_radix(value, 16).unwrap(),
                    )
                })
                .collect();
            Self::with_reads(&reads)
        }

        fn with_reads(reads: &[(u32, u32)]) -> Self {
            let mut model = Self::default();
            for (offset, value) in reads {
                model.reads.entry(*offset).or_default().push(*value);
            }
            model
        }
        fn registry(
            &mut self,
            name: &str,
            value: Result<u32, NvStatus>,
        ) -> Result<Result<u32, NvStatus>, NvStatus> {
            self.trace.push(format!("reg:{name}"));
            Ok(value)
        }
        fn called(&mut self, entry: String) -> Result<ExecutedStatus, NvStatus> {
            if self.unavailable {
                return Err(NvStatus::NOT_SUPPORTED);
            }
            self.trace.push(entry);
            Ok(ExecutedStatus::completed(NvStatus(0x33)))
        }
        fn child(&mut self, name: &str, id: u32, byte: u8) -> Result<u8, NvStatus> {
            self.trace.push(format!("{name}:{id:x}:{byte:x}"));
            Ok(byte.wrapping_add(id as u8))
        }
    }

    #[test]
    fn gm107_devinit_bus_reset_matches_original() {
        let mut bus_668 = INTERRUPT_MASK_AT_CONSTRUCT;
        let trace = include_str!("../../../../tests/oracles/gm107-devinit-bus-reset.txt");
        for registers in trace.lines() {
            let mut io = Model::from_register_trace(registers);
            gm107_reset_devinit_bus(&mut io, &mut bus_668).unwrap();
            assert_eq!(bus_668, 0x8c00_01fe);
            assert_eq!(io.trace.join(" "), registers);
        }
    }

    #[test]
    fn gp104_rebind_checks_each_finalization_write() {
        let complete = [
            (
                BUS_INTR_EN_0,
                INTERRUPT_MASK_AT_CONSTRUCT | INTERRUPT_MASK_AT_LOAD,
            ),
            (GP104_BUS_WINDOWS[0], 0xff80_0800),
            (GP104_BUS_WINDOWS[1], 0x0004_0800),
            (BUS_INTR_0, 0x10),
            (TIMEOUT_ADDRESS, 0),
        ];
        assert_eq!(
            gp104_devinit_bus_ready(&mut Model::with_reads(&complete)),
            Ok(true)
        );
        for (index, unfinished) in [0, 0x78, 0x400, 8, 0x12345].into_iter().enumerate() {
            let mut partial = complete;
            partial[index].1 = unfinished;
            assert_eq!(
                gp104_devinit_bus_ready(&mut Model::with_reads(&partial)),
                Ok(false)
            );
            for invalid in [u32::MAX, 0xbad0_0800] {
                partial[index].1 = invalid;
                assert_eq!(
                    gp104_devinit_bus_ready(&mut Model::with_reads(&partial)),
                    Err(INVALID_STATE)
                );
            }
        }
    }

    #[test]
    fn gp104_devinit_finish_matches_original() {
        for row in include_str!("../../../../tests/oracles/gp104-devinit-finish.txt").lines() {
            let mut fields = row.split('|');
            let mask = u32::from_str_radix(fields.next().unwrap(), 16).unwrap();
            let diagnostics = fields.next().unwrap();
            let registers = fields.next().unwrap();
            let mut io = Model::from_register_trace(registers);
            let mut bus_668 = INTERRUPT_MASK_AT_CONSTRUCT;
            let mut fault = String::new();
            gp104_finish_devinit(&mut io, &mut bus_668, |location, address, detail| {
                fault = format!("{location:x},{address:x},{detail:x}");
            })
            .unwrap();
            assert_eq!(bus_668, mask);
            assert_eq!(fault, diagnostics);
            io.trace
                .retain(|entry| entry.starts_with("r:") || entry.starts_with("w:"));
            assert_eq!(io.trace.join(" "), registers);
        }
    }

    impl RegisterIo for Model {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            let value = self
                .reads
                .get_mut(&offset)
                .expect("unexpected read")
                .remove(0);
            self.trace.push(format!("r:{offset:x}:{value:x}"));
            Ok(value)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.trace.push(format!("w:{offset:x}:{value:x}"));
            Ok(())
        }
    }
    impl Diagnostics for Model {
        fn log(&mut self, module: u32, location: u32) -> Result<(), NvStatus> {
            self.trace.push(format!("log:{module:x}:{location:x}"));
            Ok(())
        }
        fn log_status(
            &mut self,
            module: u32,
            location: u32,
            status: NvStatus,
        ) -> Result<(), NvStatus> {
            self.trace
                .push(format!("log:{module:x}:{location:x}:{:x}", status.0));
            Ok(())
        }
        fn log_bus_timeout(
            &mut self,
            module: u32,
            location: u32,
            address: u32,
            detail: u32,
            bit0: u32,
        ) -> Result<(), NvStatus> {
            self.trace.push(format!(
                "log:{module:x}:{location:x}:{address:x}:{detail:x}:{bit0:x}"
            ));
            Ok(())
        }
        fn assert_failed(&mut self, line: u32) -> Result<(), NvStatus> {
            self.trace.push(format!("assert:{line:x}"));
            Ok(())
        }
        fn nv046747(&mut self, status: NvStatus, line: u32) -> Result<(), NvStatus> {
            self.trace.push(format!("nv046747:{:x}:{line:x}", status.0));
            Ok(())
        }
        fn nv046752(&mut self, level: u32, status: NvStatus, line: u32) -> Result<(), NvStatus> {
            self.trace
                .push(format!("nv046752:{level:x}:{:x}:{line:x}", status.0));
            Ok(())
        }
    }
    impl ConstructServices for Model {
        fn disable_fast_flush(&mut self) -> Result<Result<u32, NvStatus>, NvStatus> {
            self.registry("RmDisableFastFlush", self.fast_flush)
        }
        fn xal_ep_egress_forward(&mut self) -> Result<Result<u32, NvStatus>, NvStatus> {
            self.registry("RmXalEpEgressForward", self.egress)
        }
        fn fbhub_relaxed_ordering_override(&mut self) -> Result<Result<u32, NvStatus>, NvStatus> {
            if self.unavailable {
                return Err(NvStatus::NOT_SUPPORTED);
            }
            self.registry("RmFbhubRelaxedOrderingOverride", self.fbhub)
        }
    }
    impl PreInitServices for Model {
        fn gpu_1f80_slot_168(&mut self, argument: u32) -> Result<ExecutedStatus, NvStatus> {
            self.called(format!("gpu_1f80_168:{argument:x}"))
        }
        fn gpu_1fb8_present(&mut self) -> Result<bool, NvStatus> {
            Ok(self.gpu_1fb8)
        }
        fn nv034073(&mut self, a: u32, b: u32, c: u32, d: u32) -> Result<ExecutedStatus, NvStatus> {
            self.called(format!("nv034073:{a:x}:{b:x}:{c:x}:{d:x}"))
        }
    }
    impl InitServices for Model {
        fn gpu_slot_598(&mut self, index: u32) -> Result<ExecutedStatus, NvStatus> {
            if self.unavailable {
                return Err(NvStatus::NOT_SUPPORTED);
            }
            self.trace.push(format!("gpu_598:{index:x}"));
            Ok(ExecutedStatus::completed(NvStatus(
                self.slot_598[index as usize],
            )))
        }
    }
    impl LoadServices for Model {
        fn nv030976(&mut self, region: u32) -> Result<ExecutedStatus, NvStatus> {
            self.called(format!("nv030976:{region:x}"))
        }
        fn gpu_slot_5c8(&mut self, region: u32) -> Result<ExecutedStatus, NvStatus> {
            self.called(format!("gpu_5c8:{region:x}"))
        }
        fn gpu_1f80_slot_4e8(&mut self) -> Result<ExecutedStatus, NvStatus> {
            self.trace.push("gpu_1f80_4e8".into());
            Ok(ExecutedStatus::completed(NvStatus(self.slot_4e8)))
        }
        fn bar2_instance_address(&mut self) -> Result<u64, NvStatus> {
            self.trace.push("bar2_address".into());
            Ok(self.address)
        }
        fn bar2_instance_aperture(&mut self) -> Result<u8, NvStatus> {
            self.trace.push("bar2_aperture".into());
            Ok(self.aperture)
        }
        fn nv039553(&mut self) -> Result<ExecutedStatus, NvStatus> {
            self.called("nv039553".into())
        }
        fn nv036619(&mut self) -> Result<bool, NvStatus> {
            self.trace.push("vgx".into());
            Ok(self.vgx)
        }
        fn gpu_22c8_11d8_present(&mut self) -> Result<bool, NvStatus> {
            Ok(self.child)
        }
        fn nv019282(&mut self, id: u32, byte: u8) -> Result<u8, NvStatus> {
            self.child("nv019282", id, byte)
        }
        fn nv019141(&mut self, id: u32, byte: u8) -> Result<u8, NvStatus> {
            self.child("nv019141", id, byte)
        }
    }

    #[test]
    fn plain_physical_sequence_from_construct_to_load() {
        let mut model = Model::default();
        let (state, status) = construct_engine(&mut model, FILL).unwrap();
        assert_eq!((status, state.bus_668), (NvStatus::OK, 0x8c00_01f0));
        assert_eq!((state.bus_5e8, state.bus_5e4), (0, 0x7777_7777));
        let mut model = Model::with_reads(&[(0x1100, 0), (0x9080, 0x2000), (0x88714, 0)]);
        let (state, status) = load(&mut model, state, 0).unwrap();
        assert_eq!((status, state.bus_668), (NvStatus::OK, 0x8c00_01fe));
        assert_eq!(
            model.trace.join(" "),
            "w:1140:8c0001f0 nv030976:1000 gpu_5c8:1000 w:1900:0 w:1904:0 w:1908:0 w:190c:0 \
             w:1910:0 w:1914:0 w:1918:0 w:191c:0 vgx r:1100:0 w:1140:8c0001fe r:9080:2000 \
             r:88714:0"
        );
    }

    #[test]
    fn bar2_block_bind_packs_address_and_aperture() {
        let mut model = Model {
            address: 0x1_2345_6000,
            aperture: 3,
            ..Model::default()
        };
        let state = State { bus_5f0: 1, ..FILL };
        assert_eq!(load_slot_188(&mut model, state, 0), Ok(NvStatus::OK));
        assert_eq!(model.trace[5], "w:24a070:b0123456");
        assert_eq!(model.trace[6..8], ["nv039553", "nv039553"]);
    }

    #[test]
    fn failed_gpu_1f80_slot_stops_load_before_the_interrupt_setup() {
        let mut model = Model {
            slot_4e8: 0x56,
            ..Model::default()
        };
        assert_eq!(load(&mut model, FILL, 1), Ok((FILL, NvStatus(0x56))));
        assert_eq!(
            model.trace[3..],
            [
                "gpu_1f80_4e8",
                "log:eeab3cf:9ac1000:56",
                "nv046747:56:9ac",
                "log:ead76d4:5f1000:56",
                "nv046752:4:56:5f"
            ]
        );
    }

    #[test]
    fn init_rejects_more_than_two_records() {
        let mut model = Model::default();
        let state = State {
            gpu_4dd8: 3,
            ..FILL
        };
        assert_eq!(init_locked(&mut model, state), Ok(INVALID_STATE));
        assert_eq!(model.trace, ["log:eeab3cf:fe0000", "assert:fe"]);
    }

    #[test]
    fn unavailable_callee_is_not_a_success() {
        let mut model = Model {
            unavailable: true,
            ..Model::default()
        };
        let state = State {
            gpu_4dd8: 1,
            ..FILL
        };
        assert_eq!(
            construct_engine(&mut model, FILL),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(
            pre_init_locked(&mut model, FILL),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(init_locked(&mut model, state), Err(NvStatus::NOT_SUPPORTED));
        model.trace.clear();
        assert_eq!(load(&mut model, FILL, 0), Err(NvStatus::NOT_SUPPORTED));
        assert_eq!(model.trace, ["w:1140:77777777"]);
    }

    fn registry(status: u32, value: u32) -> Result<u32, NvStatus> {
        if status == 0 {
            Ok(value)
        } else {
            Err(NvStatus(status))
        }
    }

    #[test]
    #[ignore = "requires the hash-pinned original bus stage oracle"]
    fn compare_original_bus_stage() {
        let path = std::env::var_os("NV_RS_BUS_STAGE_ORACLE").expect("generate the oracle first");
        let fixture = std::fs::read_to_string(path).unwrap();
        let mut count = 0;
        for line in fixture.lines() {
            let mut parts = line.split(';');
            let mut inputs = parts.next().unwrap().split_whitespace();
            let body = inputs.next().unwrap();
            let words: Vec<u32> = inputs
                .map(|word| u32::from_str_radix(word, 16).unwrap())
                .collect();
            let outputs: Vec<u32> = parts
                .next()
                .unwrap()
                .split_whitespace()
                .map(|word| u32::from_str_radix(word, 16).unwrap())
                .collect();
            let expected = parts.next().unwrap();
            let mut model = Model::default();
            let actual: Vec<u32> = match (body, words.as_slice()) {
                ("c", [bus_467, fs, fv, es, ev, bs, bv]) => {
                    model.fast_flush = registry(*fs, *fv);
                    model.egress = registry(*es, *ev);
                    model.fbhub = registry(*bs, *bv);
                    let state = State {
                        bus_467: *bus_467 as u8,
                        ..FILL
                    };
                    let (state, status) = construct_engine(&mut model, state).unwrap();
                    std::vec![
                        status.0,
                        state.bus_467.into(),
                        state.bus_469.into(),
                        state.bus_5e4,
                        state.bus_5e8.into(),
                        state.bus_668,
                    ]
                }
                ("p", [gpu_1fb8, r120070, r120078, r22430, r22438, r22434]) => {
                    model = Model::with_reads(&[
                        (0x12_0070, *r120070),
                        (0x12_0078, *r120078),
                        (0x2_2430, *r22430),
                        (0x2_2438, *r22438),
                        (0x2_2434, *r22434),
                    ]);
                    model.gpu_1fb8 = *gpu_1fb8 != 0;
                    let (state, status) = pre_init_locked(&mut model, FILL).unwrap();
                    std::vec![status.0, state.bus_664]
                }
                ("i", [count, first, second]) => {
                    model.slot_598 = [*first, *second];
                    let state = State {
                        gpu_4dd8: *count,
                        ..FILL
                    };
                    std::vec![init_locked(&mut model, state).unwrap().0]
                }
                (
                    "l",
                    [flags, slot_4e8, bus_5f0, low, high, aperture, bus_460, gpu_4384, vgx, bus_461, child, bus_668, r1100, r9084, r9088, again, r9080, r88714],
                ) => {
                    model = Model::with_reads(&[
                        (0x1100, *r1100),
                        (0x9084, *r9084),
                        (0x9088, *r9088),
                        (0x1100, *again),
                        (0x9080, *r9080),
                        (0x88714, *r88714),
                    ]);
                    model.slot_4e8 = *slot_4e8;
                    model.address = u64::from(*high) << 32 | u64::from(*low);
                    model.aperture = *aperture as u8;
                    model.vgx = *vgx != 0;
                    model.child = *child == 2;
                    let state = State {
                        bus_460: *bus_460 as u8,
                        bus_461: *bus_461 as u8,
                        bus_5f0: *bus_5f0 as u8,
                        bus_668: *bus_668,
                        gpu_1ec0_4384: *gpu_4384,
                        ..FILL
                    };
                    let (state, status) = load(&mut model, state, *flags).unwrap();
                    std::vec![status.0, state.bus_668]
                }
                ("o", [_bus_5e0]) => std::vec![post_load().0],
                _ => panic!("malformed bus stage oracle: {line}"),
            };
            assert_eq!(actual, outputs, "{line}");
            assert_eq!(model.trace.join(" "), expected, "{line}");
            count += 1;
        }
        assert_eq!(count, 4254);
    }
}
