//! GP100 PMU Falcon register backend for `gp100_cold_devinit`.
//!
//! The register sequence is tied to Linux Nouveau v6.8:
//! * `nvkm/subdev/devinit/gm200.c` for DEVINIT/PRE_OS upload and execution
//!   (`pmu_code`, `pmu_data`, `pmu_args`, `pmu_exec`);
//! * `nvkm/falcon/gm200.c` + `nvkm/subdev/pmu/gm200.c` for the PMU reset, which the
//!   caller supplies through [`Io::reset_pmu`] (`gp100_pmu_reset::reset_pmu` in the kernel).
//!
//! Imported from upstream PR 453 (Selten23) and adapted:
//! * the reset moved to the caller (see above);
//! * `read_dmem_word` writes DMEMC with the bare address, as Nouveau's `pmu_args` does
//!   (PR 453 added the read auto-increment bit 25 and a read-back);
//! * every access is checked against [`write_allowed`] / [`read_allowed`] first.
//!
//! The read-back checks on IMEMC, IMEMT, DMEMC (upload streams), MAILBOX0, BOOTVEC and
//! DMACTL are PR 453's; per its README they ran on a physical P100. They only read.

use super::bar0_poll::is_pri_fault_word;
use super::gp100_cold_devinit::{Phase, Transport};
use super::gp100_cold_post::note;

pub const PMU_BASE: u32 = 0x0010_a000;
pub const MAILBOX0: u32 = PMU_BASE + 0x040;
pub const MAILBOX1: u32 = PMU_BASE + 0x044;
pub const CPUCTL: u32 = PMU_BASE + 0x100;
pub const BOOTVEC: u32 = PMU_BASE + 0x104;
pub const HWCFG: u32 = PMU_BASE + 0x108;
pub const DMACTL: u32 = PMU_BASE + 0x10c;
pub const IMEMC: u32 = PMU_BASE + 0x180;
pub const IMEMD: u32 = PMU_BASE + 0x184;
pub const IMEMT: u32 = PMU_BASE + 0x188;
pub const DMEMC: u32 = PMU_BASE + 0x1c0;
pub const DMEMD: u32 = PMU_BASE + 0x1c4;
pub const SCTL: u32 = PMU_BASE + 0x240;
const AINCW: u32 = 1 << 24;
const SECURE: u32 = 1 << 28;

/// Registers this backend may write. The PMU reset (`Io::reset_pmu`) is the caller's and
/// writes `0x200`, `0x10a014`, `0x10a040`, `0x10a048`, `0x10a084` itself.
pub const fn write_allowed(register: u32) -> bool {
    matches!(
        register,
        MAILBOX0 | CPUCTL | BOOTVEC | DMACTL | IMEMC | IMEMD | IMEMT | DMEMC | DMEMD
    )
}

/// Registers this backend may read.
pub const fn read_allowed(register: u32) -> bool {
    matches!(
        register,
        MAILBOX0 | BOOTVEC | DMACTL | IMEMC | IMEMT | DMEMC | DMEMD
    )
}

/// Register access for the cold POST. Errors are kernel errno values.
pub trait Io {
    fn read32(&mut self, register: u32) -> Result<u32, i32>;
    fn write32(&mut self, register: u32, value: u32) -> Result<(), i32>;
    /// Busy-wait about one millisecond.
    fn wait_one_ms(&mut self);
    /// Nouveau `nvkm_falcon_reset(pmu)` for GP100: `gm200_flcn_disable` (ITFEN &= ~3,
    /// IRQMCLR = ~0, PMC_ENABLE bit 13 off) then `gm200_flcn_enable` (PMC bit 13 on, wait
    /// for the IMEM/DMEM scrub, PMU 0x084 = BOOT0).
    fn reset_pmu(&mut self) -> Result<(), i32>;
    /// Record a bring-up note.
    fn note(&mut self, code: u32, value: u32);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Io {
        register: u32,
        errno: i32,
    },
    Readback {
        register: u32,
        expected: u32,
        actual: u32,
    },
    Sentinel {
        register: u32,
        value: u32,
    },
    NonContiguous {
        expected: u32,
        actual: u32,
    },
    AddressOverflow {
        address: u32,
    },
    Denied {
        register: u32,
    },
    Reset {
        errno: i32,
    },
}

impl Error {
    /// Register (or 0) for bring-up notes.
    pub const fn register(self) -> u32 {
        match self {
            Self::Io { register, .. }
            | Self::Readback { register, .. }
            | Self::Sentinel { register, .. }
            | Self::Denied { register } => register,
            Self::NonContiguous { actual, .. } => actual,
            Self::AddressOverflow { address } => address,
            Self::Reset { .. } => 0x200,
        }
    }
}

pub struct Backend<'a, I> {
    io: &'a mut I,
    phase: Phase,
    imem_next: Option<(u32, bool)>,
    dmem_next: Option<u32>,
}

impl<'a, I: Io> Backend<'a, I> {
    pub fn new(io: &'a mut I) -> Self {
        Self {
            io,
            phase: Phase::Validate,
            imem_next: None,
            dmem_next: None,
        }
    }

    pub fn phase_reached(&self) -> Phase {
        self.phase
    }

    fn read(&mut self, register: u32) -> Result<u32, Error> {
        if !read_allowed(register) {
            return Err(Error::Denied { register });
        }
        let value = self
            .io
            .read32(register)
            .map_err(|errno| Error::Io { register, errno })?;
        // The whole `0xbad0_0000..=0xbadf_ffff` family: `0xbad0_2000` has the DEVINIT done bit
        // (`0x2000`) set, and taking it for "done" would reset the PMU during memory training.
        if is_pri_fault_word(value) {
            return Err(Error::Sentinel { register, value });
        }
        Ok(value)
    }

    fn write(&mut self, register: u32, value: u32) -> Result<(), Error> {
        if !write_allowed(register) {
            return Err(Error::Denied { register });
        }
        self.io
            .write32(register, value)
            .map_err(|errno| Error::Io { register, errno })
    }

    fn write_checked(&mut self, register: u32, value: u32) -> Result<(), Error> {
        self.write(register, value)?;
        let actual = self.read(register)?;
        if actual != value {
            return Err(Error::Readback {
                register,
                expected: value,
                actual,
            });
        }
        Ok(())
    }
}

impl<I: Io> Transport for Backend<'_, I> {
    type Error = Error;

    fn phase(&mut self, phase: Phase) {
        self.phase = phase;
        if matches!(phase, Phase::DevinitLoad | Phase::PreOsLoad) {
            self.imem_next = None;
            self.dmem_next = None;
        }
        self.io.note(note::PHASE, phase as u32);
    }

    fn reset_pmu(&mut self) -> Result<(), Self::Error> {
        self.io
            .reset_pmu()
            .map_err(|errno| Error::Reset { errno })?;
        self.imem_next = None;
        self.dmem_next = None;
        Ok(())
    }

    fn write_imem_word(
        &mut self,
        destination: u32,
        word: u32,
        secure: bool,
    ) -> Result<(), Self::Error> {
        if let Some((expected, _same_secure)) = self.imem_next {
            if destination != expected && destination & 0xff != 0 {
                return Err(Error::NonContiguous {
                    expected,
                    actual: destination,
                });
            }
            // A contiguous boot-to-code transition legitimately changes the
            // secure bit and starts a new IMEM control stream.
        }
        let start = self
            .imem_next
            .is_none_or(|(next, old)| next != destination || old != secure);
        if start {
            // pmu_code: IMEMC = 0x01000000 | sec << 28 | dst, once per image.
            let control = AINCW | destination | if secure { SECURE } else { 0 };
            self.write_checked(IMEMC, control)?;
        }
        if destination & 0xff == 0 {
            // pmu_code: IMEMT = (dst + i) >> 8 every 256 bytes.
            self.write_checked(IMEMT, destination >> 8)?;
        }
        self.write(IMEMD, word)?;
        self.imem_next = Some((
            destination.checked_add(4).ok_or(Error::AddressOverflow {
                address: destination,
            })?,
            secure,
        ));
        Ok(())
    }

    fn write_dmem_word(&mut self, destination: u32, word: u32) -> Result<(), Self::Error> {
        if self.dmem_next != Some(destination) {
            // pmu_data: DMEMC = 0x01000000 | dst, once per block.
            self.write_checked(DMEMC, AINCW | destination)?;
        }
        self.write(DMEMD, word)?;
        self.dmem_next = Some(destination.checked_add(4).ok_or(Error::AddressOverflow {
            address: destination,
        })?);
        Ok(())
    }

    fn read_dmem_word(&mut self, address: u32) -> Result<u32, Self::Error> {
        // pmu_args: DMEMC = address (no auto-increment bits), then read DMEMD.
        self.write(DMEMC, address)?;
        self.dmem_next = None;
        self.read(DMEMD)
    }

    fn write_devinit_status(&mut self, value: u32) -> Result<(), Self::Error> {
        self.write_checked(MAILBOX0, value)
    }

    fn read_devinit_status(&mut self) -> Result<u32, Self::Error> {
        self.read(MAILBOX0)
    }

    fn execute(&mut self, entry: u32) -> Result<(), Self::Error> {
        // pmu_exec: BOOTVEC = entry, DMACTL = 0, CPUCTL = 2 (start).
        self.write_checked(BOOTVEC, entry)?;
        self.write_checked(DMACTL, 0)?;
        // CPUCTL changes as soon as execution begins; no read-back.
        self.write(CPUCTL, 2)
    }

    fn wait_one_ms(&mut self) -> Result<(), Self::Error> {
        self.io.wait_one_ms();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::{collections::BTreeMap, vec::Vec};

    #[derive(Default)]
    struct MockIo {
        regs: BTreeMap<u32, u32>,
        reads: Vec<u32>,
        writes: Vec<(u32, u32)>,
        notes: Vec<(u32, u32)>,
        waits: usize,
        resets: usize,
        reset_errno: Option<i32>,
        read_err: Option<(u32, i32)>,
        write_err: Option<(u32, i32)>,
        readback_override: Option<(u32, u32)>,
    }

    impl Io for MockIo {
        fn read32(&mut self, register: u32) -> Result<u32, i32> {
            self.reads.push(register);
            if let Some((target, errno)) = self.read_err {
                if target == register {
                    return Err(errno);
                }
            }
            if let Some((target, value)) = self.readback_override {
                if target == register {
                    return Ok(value);
                }
            }
            Ok(self.regs.get(&register).copied().unwrap_or(0))
        }

        fn write32(&mut self, register: u32, value: u32) -> Result<(), i32> {
            self.writes.push((register, value));
            if let Some((target, errno)) = self.write_err {
                if target == register {
                    return Err(errno);
                }
            }
            self.regs.insert(register, value);
            Ok(())
        }

        fn wait_one_ms(&mut self) {
            self.waits += 1;
        }

        fn reset_pmu(&mut self) -> Result<(), i32> {
            self.resets += 1;
            if let Some(errno) = self.reset_errno {
                return Err(errno);
            }
            Ok(())
        }

        fn note(&mut self, code: u32, value: u32) {
            self.notes.push((code, value));
        }
    }

    #[test]
    fn allowlists_and_error_register_mapping() {
        for reg in [
            MAILBOX0, CPUCTL, BOOTVEC, DMACTL, IMEMC, IMEMD, IMEMT, DMEMC, DMEMD,
        ] {
            assert!(write_allowed(reg), "expected write allowed for {reg:#x}");
        }
        for reg in [MAILBOX1, HWCFG, SCTL, PMU_BASE, 0x200] {
            assert!(!write_allowed(reg), "expected write denied for {reg:#x}");
            assert!(!read_allowed(reg), "expected read denied for {reg:#x}");
        }

        for reg in [MAILBOX0, BOOTVEC, DMACTL, IMEMC, IMEMT, DMEMC, DMEMD] {
            assert!(read_allowed(reg), "expected read allowed for {reg:#x}");
        }
        // CPUCTL and IMEMD are write-only in this backend.
        assert!(!read_allowed(CPUCTL));
        assert!(!read_allowed(IMEMD));

        assert_eq!(
            Error::Io {
                register: MAILBOX0,
                errno: -5
            }
            .register(),
            MAILBOX0
        );
        assert_eq!(
            Error::Readback {
                register: BOOTVEC,
                expected: 1,
                actual: 2
            }
            .register(),
            BOOTVEC
        );
        assert_eq!(
            Error::Sentinel {
                register: DMEMD,
                value: 0xbad0_2000
            }
            .register(),
            DMEMD
        );
        assert_eq!(Error::Denied { register: SCTL }.register(), SCTL);
        assert_eq!(
            Error::NonContiguous {
                expected: 0x104,
                actual: 0x108
            }
            .register(),
            0x108
        );
        assert_eq!(
            Error::AddressOverflow {
                address: 0xffff_fffc
            }
            .register(),
            0xffff_fffc
        );
        assert_eq!(Error::Reset { errno: -110 }.register(), 0x200);
    }

    #[test]
    fn imem_and_dmem_streaming_phase_resets_and_errors() {
        let mut io = MockIo::default();
        let mut backend = Backend::new(&mut io);
        assert_eq!(backend.phase_reached(), Phase::Validate);

        // First IMEM word at 256-byte boundary writes IMEMC, IMEMT, then IMEMD.
        backend.write_imem_word(0x100, 0x1111_2222, false).unwrap();
        // Contiguous same-security word only writes IMEMD.
        backend.write_imem_word(0x104, 0x3333_4444, false).unwrap();
        // Contiguous security transition starts a new IMEMC stream without IMEMT.
        backend.write_imem_word(0x108, 0x5555_6666, true).unwrap();
        // Non-contiguous 256-byte aligned jump is permitted and sets IMEMC + IMEMT.
        backend.write_imem_word(0x200, 0x7777_8888, true).unwrap();
        // Non-contiguous unaligned jump is rejected without touching hardware.
        let writes_before = backend.io.writes.len();
        assert_eq!(
            backend.write_imem_word(0x208, 0x9999_aaaa, true),
            Err(Error::NonContiguous {
                expected: 0x204,
                actual: 0x208,
            })
        );
        assert_eq!(backend.io.writes.len(), writes_before);

        assert_eq!(
            backend.io.writes,
            std::vec![
                (IMEMC, AINCW | 0x100),
                (IMEMT, 1),
                (IMEMD, 0x1111_2222),
                (IMEMD, 0x3333_4444),
                (IMEMC, AINCW | SECURE | 0x108),
                (IMEMD, 0x5555_6666),
                (IMEMC, AINCW | SECURE | 0x200),
                (IMEMT, 2),
                (IMEMD, 0x7777_8888),
            ]
        );

        // Phase::DevinitLoad clears streaming state so even a contiguous address rewrites IMEMC.
        backend.io.writes.clear();
        backend.phase(Phase::DevinitLoad);
        assert_eq!(backend.phase_reached(), Phase::DevinitLoad);
        assert_eq!(
            backend.io.notes,
            std::vec![(note::PHASE, Phase::DevinitLoad as u32)]
        );
        backend.write_imem_word(0x204, 0xabcd_0001, true).unwrap();
        assert_eq!(
            backend.io.writes,
            std::vec![(IMEMC, AINCW | SECURE | 0x204), (IMEMD, 0xabcd_0001)]
        );

        // Non-load phases preserve streaming state, whereas PreOsLoad clears both IMEM and DMEM.
        backend.io.writes.clear();
        backend.phase(Phase::DevinitExecute);
        backend.write_imem_word(0x208, 0xabcd_0002, true).unwrap();
        backend.write_dmem_word(0x40, 0x10).unwrap();
        assert_eq!(
            backend.io.writes,
            std::vec![(IMEMD, 0xabcd_0002), (DMEMC, AINCW | 0x40), (DMEMD, 0x10)]
        );

        backend.io.writes.clear();
        backend.phase(Phase::PreOsLoad);
        // Contiguous IMEM (0x20c) and DMEM (0x44) must both re-emit IMEMC/DMEMC after PreOsLoad.
        backend.write_imem_word(0x20c, 0xabcd_0003, true).unwrap();
        backend.write_dmem_word(0x44, 0x20).unwrap();
        backend.write_dmem_word(0x48, 0x21).unwrap();
        backend.write_dmem_word(0x80, 0x30).unwrap();
        // read_dmem_word writes bare DMEMC (no AINCW) and invalidates dmem_next.
        backend.io.regs.insert(DMEMD, 0xdead_beef);
        assert_eq!(backend.read_dmem_word(0x40), Ok(0xdead_beef));
        // Subsequent write at previous sequential address 0x84 must re-emit DMEMC.
        backend.write_dmem_word(0x84, 0x40).unwrap();
        assert_eq!(
            backend.io.writes,
            std::vec![
                (IMEMC, AINCW | SECURE | 0x20c),
                (IMEMD, 0xabcd_0003),
                (DMEMC, AINCW | 0x44),
                (DMEMD, 0x20),
                (DMEMD, 0x21),
                (DMEMC, AINCW | 0x80),
                (DMEMD, 0x30),
                (DMEMC, 0x40),
                (DMEMC, AINCW | 0x84),
                (DMEMD, 0x40),
            ]
        );

        // Address overflow after writing 0xffff_fffc is reported on both IMEM and DMEM.
        backend.reset_pmu().unwrap();
        assert_eq!(backend.io.resets, 1);
        assert_eq!(
            backend.write_imem_word(0xffff_fffc, 1, false),
            Err(Error::AddressOverflow {
                address: 0xffff_fffc
            })
        );
        assert_eq!(
            backend.write_dmem_word(0xffff_fffc, 2),
            Err(Error::AddressOverflow {
                address: 0xffff_fffc
            })
        );
    }

    #[test]
    fn status_execute_wait_and_failure_modes() {
        let mut io = MockIo::default();
        let mut backend = Backend::new(&mut io);

        backend.write_devinit_status(0x2000).unwrap();
        assert_eq!(backend.read_devinit_status(), Ok(0x2000));

        // PRI fault sentinel 0xbad0_2000 (which has the 0x2000 done bit set) must fail.
        backend.io.regs.insert(MAILBOX0, 0xbad0_2000);
        assert_eq!(
            backend.read_devinit_status(),
            Err(Error::Sentinel {
                register: MAILBOX0,
                value: 0xbad0_2000,
            })
        );
        backend.io.regs.insert(DMEMD, 0xbadf_ffff);
        assert_eq!(
            backend.read_dmem_word(0x10),
            Err(Error::Sentinel {
                register: DMEMD,
                value: 0xbadf_ffff,
            })
        );

        // execute writes+reads back BOOTVEC and DMACTL, then writes CPUCTL=2 without reading it.
        backend.io.writes.clear();
        backend.io.reads.clear();
        backend.execute(0x120).unwrap();
        assert_eq!(
            backend.io.writes,
            std::vec![(BOOTVEC, 0x120), (DMACTL, 0), (CPUCTL, 2)]
        );
        assert_eq!(backend.io.reads, std::vec![BOOTVEC, DMACTL]);

        // wait_one_ms forwards to Io.
        backend.wait_one_ms().unwrap();
        assert_eq!(backend.io.waits, 1);

        // Readback mismatch on BOOTVEC aborts before writing DMACTL/CPUCTL.
        backend.io.writes.clear();
        backend.io.readback_override = Some((BOOTVEC, 0x999));
        assert_eq!(
            backend.execute(0x120),
            Err(Error::Readback {
                register: BOOTVEC,
                expected: 0x120,
                actual: 0x999,
            })
        );
        assert_eq!(backend.io.writes, std::vec![(BOOTVEC, 0x120)]);

        // Readback mismatch on DMACTL aborts before writing CPUCTL.
        backend.io.writes.clear();
        backend.io.readback_override = Some((DMACTL, 1));
        assert_eq!(
            backend.execute(0x120),
            Err(Error::Readback {
                register: DMACTL,
                expected: 0,
                actual: 1,
            })
        );
        assert_eq!(backend.io.writes, std::vec![(BOOTVEC, 0x120), (DMACTL, 0)]);
        backend.io.readback_override = None;

        // Read/write/reset errnos map to Error::Io and Error::Reset.
        backend.io.write_err = Some((MAILBOX0, -19));
        assert_eq!(
            backend.write_devinit_status(1),
            Err(Error::Io {
                register: MAILBOX0,
                errno: -19,
            })
        );
        backend.io.write_err = None;

        backend.io.read_err = Some((MAILBOX0, -5));
        assert_eq!(
            backend.read_devinit_status(),
            Err(Error::Io {
                register: MAILBOX0,
                errno: -5,
            })
        );
        backend.io.read_err = None;

        backend.io.reset_errno = Some(-110);
        assert_eq!(backend.reset_pmu(), Err(Error::Reset { errno: -110 }));

        // Direct read/write of disallowed registers returns Error::Denied without I/O.
        let reads_before = backend.io.reads.len();
        let writes_before = backend.io.writes.len();
        assert_eq!(
            backend.read(CPUCTL),
            Err(Error::Denied { register: CPUCTL })
        );
        assert_eq!(
            backend.write(SCTL, 1),
            Err(Error::Denied { register: SCTL })
        );
        assert_eq!(backend.io.reads.len(), reads_before);
        assert_eq!(backend.io.writes.len(), writes_before);
    }
}
