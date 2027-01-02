//! GV100 bodies behind the cross-object services of OBJACR Load and Unload
//! (`acr_load::Services`, `acr_unload::Services`, `acr_wpr_region::Services`).
//!
//! Each function names the original body and how the GV100 selection was
//! established; analysis/closed-driver-580/acr-load-implementation-notes.md,
//! section 9, has the evidence per item. All of them are compared with the
//! original instructions by tools/check_gpu_acr_inputs_binary.py (ignored
//! test `compare_original_acr_inputs`).
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// Register the Jtag function at +100 reads.
pub const JTAG_REGISTER: u32 = 0x13_73a0;
/// Byte +108 of the Jtag object (GPU+1e70) on GV100: its creator
/// `_nv006537rm` stores bit (chip & 31) of 0x3ef for chip HAL 0x23.
pub const GV100_JTAG_108: bool = true;
/// First of the scratch registers the OBJVBIOS function at +238 indexes.
pub const SCRATCH_BASE: u32 = 0x1580;
/// Byte +234 of the Lpwr object (GPU+22c8) on GV100, property initializer
/// `_nv005803rm`.
pub const GV100_LPWR_234: bool = true;
/// Byte +3c4 of the Lpwr child (Lpwr+11b8) on GV100: `_nv021638rm` clears it
/// after creation and its only setters (`_nv051211rm`, `_nv051212rm`) are
/// bound at +168 on other chips; GV100 binds the constant body `_nv051209rm`.
pub const GV100_LPWR_CHILD_3C4: bool = false;
/// MemorySystem+8ccf on GV100, property initializer `_nv005807rm`.
pub const GV100_MEMORY_8CCF: bool = false;
/// Byte +2d8 of the OBJVBIOS object on GV100, property initializer `_nv005846rm`.
pub const GV100_VBIOS_2D8: bool = true;
/// The flush-buffer address register and the shift `_nv041610rm` returns.
pub const FLUSH_ADDRESS_REGISTER: u32 = 0x10_0c10;
pub const FLUSH_ADDRESS_SHIFT: u32 = 8;
/// Owner tag, bytes and alignment of the flush buffer's first request.
pub const FLUSH_TAG: u32 = 0xad;
pub const FLUSH_BYTES: u64 = 0x1000;
/// Highest bus address of the buffer's last byte the first request accepts.
pub const FLUSH_ADDRESS_LIMIT: u64 = 0xff_ffff_ffff;

/// A path of an original body that is not implemented.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unsupported {
    /// `_nv031156rm` asks the PCI lookup `_nv030949rm` (GPU+69e4 == 3).
    PciLookup,
    /// The Lpwr child's function at +170 (child byte +3c4 set).
    LpwrChild,
    /// The second request of `_nv041625rm` after the first one failed or
    /// returned an address beyond 40 bits.
    FlushBufferRetry,
    /// A flush buffer descriptor without an address (the original asserts).
    FlushBufferAddress,
}

/// The GPU bytes `_nv031156rm` reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuCheck {
    pub byte_915: bool,
    pub byte_917: bool,
    /// The word at +918 (bytes +918 and +919).
    pub word_918: u16,
    pub byte_926: bool,
    pub word_908: u32,
    pub word_69e4: u32,
    pub byte_963: bool,
    pub byte_949: bool,
    pub byte_90c: bool,
    /// Byte +100 of the GPU+2430 object, false without the object.
    pub child_2430_100: bool,
}

/// `_nv030927rm`: no bit of 23:8 of GPU+908 is set.
pub const fn attached(word_908: u32) -> bool {
    word_908 & 0x00ff_ff00 == 0
}

/// `_nv031156rm(gpu, 0, out)` with the GV100 function at GPU+2c8
/// (`_nv031157rm`, constant zero). Returns the status and the word it stores
/// through `out` (none on the zero paths).
pub fn gpu_check(gpu: GpuCheck) -> Result<(NvStatus, Option<u32>), Unsupported> {
    if gpu.byte_917 || gpu.word_918 != 0 || gpu.byte_926 {
        return Ok((NvStatus(0x10), Some(0xffff_ffff)));
    }
    if !gpu.byte_915 {
        return Ok((NvStatus(0xf), Some(0xffff_ffff)));
    }
    if attached(gpu.word_908) || gpu.word_69e4 == 1 {
        return Ok((NvStatus::OK, None));
    }
    if gpu.word_69e4 == 3 {
        return Err(Unsupported::PciLookup);
    }
    if gpu.byte_963 || gpu.child_2430_100 || gpu.byte_949 || gpu.byte_90c {
        return Ok((NvStatus::OK, None));
    }
    Ok((NvStatus(0x11), Some(0xffff_ffff)))
}

/// The Jtag function at +100 on GV100, `_nv039060rm`: bit 3 of the register
/// is clear.
pub fn jtag_slot_100<S: RegisterIo>(io: &mut S) -> Result<bool, NvStatus> {
    Ok(io.read32(JTAG_REGISTER)? >> 3 & 1 == 0)
}

/// The OBJVBIOS function at +238 on GV100, `_nv060173rm`: scratch register
/// `index` (a byte).
pub fn vbios_slot_238<S: RegisterIo>(io: &mut S, index: u32) -> Result<u32, NvStatus> {
    io.read32(SCRATCH_BASE + (index & 0xff) * 4)
}

/// The OBJVBIOS function at +240 on GV100, `_nv060210rm`: stores `value` in
/// scratch register `index` (a byte).
pub fn vbios_slot_240<S: RegisterIo>(io: &mut S, index: u32, value: u32) -> Result<(), NvStatus> {
    io.write32(SCRATCH_BASE + (index & 0xff) * 4, value)
}

/// The function at +178 of the Lpwr child on GV100, `_nv051199rm`: nothing
/// while the child's byte +3c4 is clear.
pub fn lpwr_child_slot_178(byte_3c4: bool) -> Result<NvStatus, Unsupported> {
    if byte_3c4 {
        Err(Unsupported::LpwrChild)
    } else {
        Ok(NvStatus::OK)
    }
}

/// Memory services of the flush buffer.
pub trait FlushServices: RegisterIo {
    /// `_nv043694rm` (one contiguous page of system memory, alignment
    /// `1 << FLUSH_ADDRESS_SHIFT`, cache attribute 1, flags 1), the owner tag
    /// `FLUSH_TAG`, `_nv043691rm` and `_nv043721rm(descriptor, 1, 0)`: the
    /// address the GPU uses for the page. The inner error is the status of
    /// the creation.
    fn flush_page(&mut self) -> Result<Result<u64, NvStatus>, NvStatus>;
}

/// Puts the page of system memory at `address` in [`FLUSH_ADDRESS_REGISTER`] and reads it back
/// (`kmemsysProgramSysmemFlushBuffer_GM107`: bits 39:8).
pub fn set_flush_address<S: RegisterIo>(io: &mut S, address: u64) -> Result<(), NvStatus> {
    write_flush_register(io, flush_register_value(address)?)
}

/// What [`FLUSH_ADDRESS_REGISTER`] holds for a page at `address`, if it can.
pub fn flush_register_value(address: u64) -> Result<u32, NvStatus> {
    if address == 0 || !address.is_multiple_of(FLUSH_BYTES) || address > FLUSH_ADDRESS_LIMIT {
        return Err(crate::rmapi::status::INVALID_ADDRESS);
    }
    Ok((address >> FLUSH_ADDRESS_SHIFT) as u32)
}

/// Takes the page out of [`FLUSH_ADDRESS_REGISTER`]. The page may be freed only after `Ok`: until
/// the register reads 0 the GPU may still use it.
pub fn clear_flush_address<S: RegisterIo>(io: &mut S) -> Result<(), NvStatus> {
    write_flush_register(io, 0)
}

fn write_flush_register<S: RegisterIo>(io: &mut S, value: u32) -> Result<(), NvStatus> {
    io.write32(FLUSH_ADDRESS_REGISTER, value)?;
    if io.read32(FLUSH_ADDRESS_REGISTER)? != value {
        return Err(crate::rmapi::status::INVALID_STATE);
    }
    Ok(())
}

/// `_nv041589rm` with the GV100 KernelMemorySystem function at +160,
/// `_nv041625rm`: programs the address of a page of system memory into
/// `FLUSH_ADDRESS_REGISTER`, allocating the page on the first call.
/// `buffer` is KernelMemorySystem+448 (none while +440 is null).
pub fn flush_buffer<S: FlushServices>(
    io: &mut S,
    gpu_e00: u16,
    buffer: &mut Option<u64>,
) -> Result<Result<NvStatus, Unsupported>, NvStatus> {
    if gpu_e00 != 0 {
        return Ok(Ok(NvStatus::OK));
    }
    let address = match *buffer {
        Some(0) => return Ok(Err(Unsupported::FlushBufferAddress)),
        Some(address) => address,
        None => match io.flush_page()? {
            Err(status) => return Ok(Ok(status)),
            Ok(address) => {
                if address
                    .checked_add(0xfff)
                    .is_none_or(|last| last > FLUSH_ADDRESS_LIMIT)
                    || address == 0
                {
                    return Ok(Err(Unsupported::FlushBufferRetry));
                }
                *buffer = Some(address);
                address
            }
        },
    };
    io.read32(FLUSH_ADDRESS_REGISTER)?;
    io.write32(
        FLUSH_ADDRESS_REGISTER,
        (address >> FLUSH_ADDRESS_SHIFT) as u32,
    )?;
    Ok(Ok(NvStatus::OK))
}

/// What `_nv031481rm` reads of one GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InterruptGpu {
    pub word_908: u32,
    /// Element count of the vector at Intr+430, which Intr InitLocked fills.
    pub intr_448: u32,
}

/// `_nv031481rm(mask, engines, repeat)`: for each GPU instance of `mask` in
/// ascending order, the stall service `_nv037739rm` when the GPU is attached
/// (`attached`) and its interrupt vector is not empty. A missing GPU ends the
/// walk. `service` receives the instance.
pub fn interrupt_service<E>(
    mask: u32,
    mut lookup: impl FnMut(u32) -> Result<Option<InterruptGpu>, E>,
    mut service: impl FnMut(u32) -> Result<(), E>,
) -> Result<(), E> {
    for instance in 0..32 {
        if mask >> instance & 1 == 0 {
            continue;
        }
        let Some(gpu) = lookup(instance)? else {
            return Ok(());
        };
        if attached(gpu.word_908) && gpu.intr_448 != 0 {
            service(instance)?;
        }
    }
    Ok(())
}

/// The OBJACR bytes Load and Unload read, beyond those `lsfm_mask::Acr`
/// follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcrBytes {
    pub byte_37b: bool,
    pub byte_37c: bool,
    /// The HS image's status is read from SEC2.
    pub byte_37f: bool,
    /// The shadow copy uses a copy-engine channel.
    pub byte_385: bool,
    pub byte_386: bool,
    pub byte_38b: bool,
    pub byte_38e: bool,
    pub byte_38f: bool,
    pub byte_390: bool,
    pub byte_391: bool,
    pub byte_529: bool,
}

/// OBJACR after its creation on GV100: zeroed storage and the property
/// initializer `_nv005809rm`.
pub const GV100_ACR_BYTES: AcrBytes = AcrBytes {
    byte_37b: false,
    byte_37c: false,
    byte_37f: true,
    byte_385: true,
    byte_386: true,
    byte_38b: false,
    byte_38e: false,
    byte_38f: false,
    byte_390: false,
    byte_391: false,
    byte_529: false,
};

/// What OBJACR ConstructEngine reads on a GV100.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcrConstruct {
    /// The registry answers in the order of `lsfm_mask::ACR_KEYS`.
    pub registry: [Option<u32>; 13],
    /// Bit 0 of fuse word 0x21434, which `_nv030951rm`
    /// (`lsfm_mask::fuse_predicate`) reads unless GPU+4de4 is set.
    pub fuse: bool,
    /// The dword at +d8c of the PMU class object, none without the object.
    pub pmu_d8c: Option<u32>,
    pub gpu_4de4: bool,
    pub gpu_4de5: bool,
    pub gpu_914: bool,
    pub gpu_92b: bool,
}

/// OBJACR ConstructEngine `_nv016731rm` on a GV100 (the chip predicates
/// `_nv054304rm`, `_nv054310rm`, `_nv054315rm` and `_nv054316rm` are false
/// there): the bytes it leaves from `GV100_ACR_BYTES`.
pub fn acr_construct_gv100(inputs: AcrConstruct) -> AcrBytes {
    let mut acr = GV100_ACR_BYTES;
    let key = |position: usize| inputs.registry[position];
    if key(2) == Some(1) {
        acr.byte_37b = true;
        acr.byte_391 = false;
    }
    if key(3) == Some(1) {
        acr.byte_37c = true;
    }
    match key(5) {
        Some(1) => acr.byte_37f = true,
        Some(0) => acr.byte_37f = false,
        _ => {}
    }
    if let Some(value) = key(7) {
        acr.byte_385 = value & 1 != 0;
    }
    if let Some(value) = key(9) {
        let field = |shift: u32, byte: &mut bool| match value >> shift & 3 {
            3 => *byte = false,
            1 => *byte = true,
            _ => {}
        };
        field(0, &mut acr.byte_38e);
        field(2, &mut acr.byte_38f);
        field(4, &mut acr.byte_390);
    }
    if key(10).is_some_and(|mode| mode != 0) {
        acr.byte_391 = false;
    }
    if let Some(value) = key(11) {
        acr.byte_391 = value != 0;
    }
    if let Some(value) = key(12) {
        acr.byte_529 = value != 0;
    }
    // `_nv030951rm` answers false without a read when GPU+4de4 is set.
    if !inputs.fuse || inputs.gpu_4de4 {
        acr.byte_390 = false;
        acr.byte_38e = false;
        acr.byte_38f = false;
    }
    if inputs.gpu_4de5 && !acr.byte_37c {
        acr.byte_37b = true;
    }
    if !inputs.gpu_4de4 && !inputs.fuse {
        acr.byte_37b = true;
        acr.byte_391 = false;
    }
    if inputs.pmu_d8c != Some(0) {
        acr.byte_37b = true;
    }
    if inputs.gpu_914 && !inputs.gpu_92b {
        acr.byte_37b = true;
    }
    acr
}

#[cfg(test)]
mod flush_address_tests {
    use super::*;
    use crate::rmapi::status;

    struct Io {
        value: u32,
        ignore_writes: bool,
    }

    impl RegisterIo for Io {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            assert_eq!(offset, FLUSH_ADDRESS_REGISTER);
            Ok(self.value)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            assert_eq!(offset, FLUSH_ADDRESS_REGISTER);
            if !self.ignore_writes {
                self.value = value;
            }
            Ok(())
        }
    }

    /// Stock 580.178.04 on a Tesla M10 [T] finds the last driver's 0xff2240 and writes 0xff3790.
    #[test]
    fn the_flush_address_replaces_the_last_drivers_and_is_confirmed() {
        let mut io = Io {
            value: 0xff_2240,
            ignore_writes: false,
        };
        assert_eq!(set_flush_address(&mut io, 0xff37_9000), Ok(()));
        assert_eq!(io.value, 0xff_3790);
        assert_eq!(clear_flush_address(&mut io), Ok(()));
        assert_eq!(io.value, 0);

        let mut stuck = Io {
            value: 0xff_2240,
            ignore_writes: true,
        };
        assert_eq!(
            set_flush_address(&mut stuck, 0xff37_9000),
            Err(status::INVALID_STATE)
        );
        assert_eq!(clear_flush_address(&mut stuck), Err(status::INVALID_STATE));
    }

    #[test]
    fn a_flush_address_the_register_cannot_hold_is_not_written() {
        for address in [0, 0xff37_9100, 1 << 40] {
            let mut io = Io {
                value: 0xff_2240,
                ignore_writes: false,
            };
            assert_eq!(
                set_flush_address(&mut io, address),
                Err(status::INVALID_ADDRESS)
            );
            assert_eq!(io.value, 0xff_2240);
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::{format, string::String, vec::Vec};

    struct Model {
        reads: Vec<u32>,
        pages: Vec<Result<u64, NvStatus>>,
        trace: Vec<String>,
    }
    impl RegisterIo for Model {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            let value = self.reads.remove(0);
            self.trace.push(format!("r:{offset:x}:{value:x}"));
            Ok(value)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.trace.push(format!("w:{offset:x}:{value:x}"));
            Ok(())
        }
    }
    impl FlushServices for Model {
        fn flush_page(&mut self) -> Result<Result<u64, NvStatus>, NvStatus> {
            self.trace.push("mc:1000:100:1:1:1".into());
            let page = self.pages.remove(0);
            if let Ok(address) = page {
                self.trace.push(format!("ma:{FLUSH_TAG:x}:0"));
                self.trace.push(format!("mp:{address:x}"));
            }
            Ok(page)
        }
    }
    fn model(reads: &[u32]) -> Model {
        Model {
            reads: reads.to_vec(),
            pages: Vec::new(),
            trace: Vec::new(),
        }
    }

    #[test]
    fn traced_v100_values() {
        // Transcript lines 140588 and 140590: the Jtag bit is set, the
        // scratch word's field 15:12 is 2.
        assert_eq!(jtag_slot_100(&mut model(&[0xa])), Ok(false));
        let mut scratch = model(&[0x2208_2045]);
        assert_eq!(vbios_slot_238(&mut scratch, 6), Ok(0x2208_2045));
        assert_eq!(scratch.trace, ["r:1598:22082045"]);
        // Lines 138803 and 138804: the buffer exists and is programmed again.
        let mut flush = model(&[0x005f_bf50]);
        let mut buffer = Some(0x5fbf_5000);
        assert_eq!(
            flush_buffer(&mut flush, 0, &mut buffer),
            Ok(Ok(NvStatus::OK))
        );
        assert_eq!(flush.trace, ["r:100c10:5fbf50", "w:100c10:5fbf50"]);
        // First open: attached, connected, nothing lost.
        let first_open = GpuCheck {
            byte_915: true,
            ..GpuCheck::default()
        };
        assert_eq!(gpu_check(first_open), Ok((NvStatus::OK, None)));
    }

    #[test]
    #[ignore = "requires the hash-pinned original ACR inputs oracle"]
    fn compare_original_acr_inputs() {
        let path = std::env::var_os("NV_RS_ACR_INPUTS_ORACLE").expect("generate the oracle first");
        let fixture = std::fs::read_to_string(path).unwrap();
        let hex = |word: &str| u64::from_str_radix(word, 16).unwrap();
        let mut counts = std::collections::BTreeMap::new();
        for line in fixture.lines() {
            let fields: Vec<&str> = line.split(';').collect();
            let [kind, inputs, status, extra, expected] = fields.as_slice() else {
                panic!("malformed oracle row");
            };
            let v: Vec<u64> = inputs.split_whitespace().map(hex).collect();
            let extra: Vec<u64> = extra.split_whitespace().map(hex).collect();
            let status = hex(status) as u32;
            *counts.entry(*kind).or_insert(0) += 1;
            match *kind {
                "G" => {
                    let gpu = GpuCheck {
                        byte_915: v[0] != 0,
                        byte_917: v[1] != 0,
                        word_918: (v[2] | v[3] << 8) as u16,
                        byte_926: v[4] != 0,
                        byte_963: v[5] != 0,
                        byte_949: v[6] != 0,
                        byte_90c: v[7] != 0,
                        word_908: v[8] as u32,
                        word_69e4: v[9] as u32,
                        child_2430_100: v[10] == 1,
                    };
                    match gpu_check(gpu) {
                        Ok((actual, stored)) => {
                            assert_eq!(actual.0, status, "{line}");
                            assert_eq!(u64::from(stored.unwrap_or(0x7777_7777)), extra[0]);
                            assert_eq!(*expected, "", "{line}");
                        }
                        Err(error) => {
                            assert_eq!(error, Unsupported::PciLookup);
                            assert!(expected.starts_with("pci:"), "{line}");
                        }
                    }
                }
                "J" => {
                    let mut io = model(&[v[0] as u32]);
                    assert_eq!(u32::from(jtag_slot_100(&mut io).unwrap()), status, "{line}");
                    assert_eq!(io.trace.join(" "), *expected, "{line}");
                }
                "V" => {
                    let mut io = model(&[v[1] as u32]);
                    assert_eq!(vbios_slot_238(&mut io, v[0] as u32), Ok(status), "{line}");
                    assert_eq!(io.trace.join(" "), *expected, "{line}");
                }
                "P" => match lpwr_child_slot_178(v[0] != 0) {
                    Ok(actual) => {
                        assert_eq!((actual.0, *expected), (status, ""), "{line}");
                    }
                    Err(error) => {
                        assert_eq!(error, Unsupported::LpwrChild);
                        assert!(expected.starts_with("c170"), "{line}");
                    }
                },
                "F" => {
                    let existing = v[1] == 1;
                    let mut io = model(&[v[3] as u32]);
                    let mut buffer = existing.then_some(v[2]);
                    if !existing {
                        io.pages.push(match v[4] {
                            0 => Ok(v[2]),
                            failed => Err(NvStatus(failed as u32)),
                        });
                    }
                    let actual = flush_buffer(&mut io, v[0] as u16, &mut buffer).unwrap();
                    assert_eq!(actual, Ok(NvStatus(status)), "{line}");
                    assert_eq!(io.trace.join(" "), *expected, "{line}");
                    if !existing {
                        assert_eq!(buffer.unwrap_or(0), extra[1], "{line}");
                    }
                }
                "S" => {
                    let mut trace = Vec::new();
                    let seen = core::cell::RefCell::new(Vec::new());
                    interrupt_service::<()>(
                        v[0] as u32,
                        |instance| {
                            seen.borrow_mut().push(format!("gpu:{instance:x}"));
                            Ok((v[1] >> instance & 1 != 0).then_some(InterruptGpu {
                                word_908: if instance == 0 { v[2] as u32 } else { 0 },
                                intr_448: if instance == 0 { v[3] } else { v[4] } as u32,
                            }))
                        },
                        |instance| {
                            seen.borrow_mut()
                                .push(format!("svc:{instance:x}:{:x}", v[5] & 0xff));
                            Ok(())
                        },
                    )
                    .unwrap();
                    trace.append(&mut seen.borrow_mut());
                    assert_eq!(trace.join(" "), *expected, "{line}");
                }
                _ => panic!("unknown row kind"),
            }
        }
        let counts: Vec<_> = counts.into_iter().collect();
        assert_eq!(
            counts,
            [
                ("F", 60),
                ("G", 2464),
                ("J", 7),
                ("P", 6),
                ("S", 972),
                ("V", 24)
            ]
        );
    }
    #[test]
    #[ignore = "requires the hash-pinned original OBJACR ConstructEngine oracle"]
    fn compare_original_acr_construct() {
        let path =
            std::env::var_os("NV_RS_ACR_CONSTRUCT_ORACLE").expect("generate the oracle first");
        let fixture = std::fs::read_to_string(path).unwrap();
        let hex = |word: &str| u64::from_str_radix(word, 16).unwrap();
        let mut count = 0;
        for line in fixture.lines() {
            let fields: Vec<&str> = line.split(';').collect();
            let [inputs, status, before, after] = fields.as_slice() else {
                panic!("malformed oracle row");
            };
            let mut registry = [None; 13];
            let mut v = Vec::new();
            for token in inputs.split_whitespace() {
                if token.contains('=') {
                    for answer in token.split(',') {
                        let (name, value) = answer.split_once('=').unwrap();
                        let position = crate::gpu::lsfm_mask::ACR_KEYS
                            .iter()
                            .position(|key| *key == name)
                            .unwrap();
                        registry[position] = Some(hex(value) as u32);
                    }
                } else {
                    v.push(hex(token));
                }
            }
            let bytes = |acr: AcrBytes| {
                [
                    acr.byte_37b,
                    acr.byte_37c,
                    acr.byte_37f,
                    acr.byte_385,
                    acr.byte_386,
                    acr.byte_38b,
                    acr.byte_38e,
                    acr.byte_38f,
                    acr.byte_390,
                    acr.byte_391,
                    acr.byte_529,
                ]
                .map(u64::from)
                .to_vec()
            };
            let words = |text: &str| text.split_whitespace().map(hex).collect::<Vec<_>>();
            assert_eq!(hex(status), 0, "{line}");
            assert_eq!(bytes(GV100_ACR_BYTES), words(before), "{line}");
            // fuse, PMU present, PMU+d8c, GPU+90e, +4de2, +4de4, +4de5, +914, +92b.
            let actual = acr_construct_gv100(AcrConstruct {
                registry,
                fuse: v[0] != 0,
                pmu_d8c: (v[1] != 0).then_some(v[2] as u32),
                gpu_4de4: v[5] != 0,
                gpu_4de5: v[6] != 0,
                gpu_914: v[7] != 0,
                gpu_92b: v[8] != 0,
            });
            assert_eq!(bytes(actual), words(after), "{line}");
            count += 1;
        }
        assert_eq!(count, 1127);
    }
}
