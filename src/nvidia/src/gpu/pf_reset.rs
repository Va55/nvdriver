//! The state a PF must be in after the function-level reset that releases a VF reservation left unconfirmed by an
//! earlier binding. Stock 580 has no such recovery: `kgspBootstrap` refuses a boot while WPR2 is up and asks for a
//! reset. The checks are the ones stock makes before it boots: GSP Falcon halt + GFW boot completion
//! (`gpuWaitForGfwBootComplete_TU102` / `_nv031457rm`), WPR2 down (`kgspIsWpr2Up_TU102`), and `PMC_BOOT_0`
//! naming the same chip.

use super::bar0_poll::is_pri_fault_word;
use super::gsp_hs_falcon::{flcn_off, FalconRegs};

const PMC_BOOT_0: u32 = 0x0;
const GSP_FALCON_CPUCTL: u32 = FalconRegs::GA102_GSP.reg_base + flcn_off::CPUCTL;
const GFW_BOOT_READABLE: u32 = 0x11_8128;
const GFW_BOOT_PROGRESS: u32 = 0x11_8234;
const GFW_BOOT_COMPLETED: u8 = 0xff;
const WPR2_ADDR_HI: u32 = 0x1f_a828;
const GFW_BOOT_POLLS: u32 = 0x802;

pub trait Io {
    fn read32(&mut self, offset: u32) -> Result<u32, i32>;
    fn delay_1ms(&mut self);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Read(i32),
    MmioFault { offset: u32, observed: u32 },
    Boot0 { expected: u32, observed: u32 },
    GfwBoot(u8),
    Wpr2Up(u32),
}

pub fn verify_clean<I: Io>(io: &mut I, boot0: u32) -> Result<(), Fault> {
    let observed = read(io, PMC_BOOT_0)?;
    if observed != boot0 {
        return Err(Fault::Boot0 {
            expected: boot0,
            observed,
        });
    }
    gfw_boot_completed(io)?;
    match read(io, WPR2_ADDR_HI)? {
        hi if hi >> 4 != 0 => Err(Fault::Wpr2Up(hi)),
        _ => Ok(()),
    }
}

fn gfw_boot_completed<I: Io>(io: &mut I) -> Result<(), Fault> {
    let mut progress = 0;
    for _ in 0..GFW_BOOT_POLLS {
        let cpuctl = read(io, GSP_FALCON_CPUCTL)?;
        if cpuctl & flcn_off::CPUCTL_HALTED != 0 && read(io, GFW_BOOT_READABLE)? & 1 != 0 {
            progress = read(io, GFW_BOOT_PROGRESS)? as u8;
            if progress == GFW_BOOT_COMPLETED {
                return Ok(());
            }
        }
        io.delay_1ms();
    }
    Err(Fault::GfwBoot(progress))
}

fn read<I: Io>(io: &mut I, offset: u32) -> Result<u32, Fault> {
    let value = io.read32(offset).map_err(Fault::Read)?;
    if is_pri_fault_word(value) {
        return Err(Fault::MmioFault {
            offset,
            observed: value,
        });
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOOT0: u32 = 0x1b70_00a1;

    struct Chip {
        boot0: u32,
        halted_after: u32,
        readable_after: u32,
        progress: u32,
        wpr2_hi: u32,
        delays: u32,
        fail: Option<u32>,
    }

    impl Chip {
        fn clean() -> Self {
            Self {
                boot0: BOOT0,
                halted_after: 0,
                readable_after: 3,
                progress: 0xff,
                wpr2_hi: 0,
                delays: 0,
                fail: None,
            }
        }
    }

    impl Io for Chip {
        fn read32(&mut self, offset: u32) -> Result<u32, i32> {
            if self.fail == Some(offset) {
                return Err(-5);
            }
            Ok(match offset {
                PMC_BOOT_0 => self.boot0,
                GSP_FALCON_CPUCTL => {
                    if self.delays >= self.halted_after {
                        flcn_off::CPUCTL_HALTED
                    } else {
                        0
                    }
                }
                GFW_BOOT_READABLE => u32::from(self.delays >= self.readable_after),
                GFW_BOOT_PROGRESS => self.progress,
                WPR2_ADDR_HI => self.wpr2_hi,
                _ => unreachable!(),
            })
        }

        fn delay_1ms(&mut self) {
            self.delays += 1;
        }
    }

    #[test]
    fn reset_pf_is_clean_once_gfw_boot_completes_with_wpr2_down() {
        let mut chip = Chip::clean();
        assert_eq!(verify_clean(&mut chip, BOOT0), Ok(()));
        assert_eq!(chip.delays, 3);
    }

    #[test]
    fn reset_pf_with_wpr2_up_or_another_chip_is_not_clean() {
        let mut chip = Chip {
            wpr2_hi: 0x0ff0,
            ..Chip::clean()
        };
        assert_eq!(verify_clean(&mut chip, BOOT0), Err(Fault::Wpr2Up(0x0ff0)));
        let mut chip = Chip {
            boot0: 0x1b80_00a1,
            ..Chip::clean()
        };
        assert_eq!(
            verify_clean(&mut chip, BOOT0),
            Err(Fault::Boot0 {
                expected: BOOT0,
                observed: 0x1b80_00a1
            })
        );
        assert_eq!(chip.delays, 0);
    }

    #[test]
    fn reset_pf_waits_for_falcon_halt_and_rejects_mmio_fault_words() {
        // Stale progress 0x3ff while GSP Falcon is still running must wait for CPUCTL_HALTED.
        let mut chip = Chip {
            halted_after: 5,
            readable_after: 0,
            progress: 0x3ff,
            ..Chip::clean()
        };
        assert_eq!(verify_clean(&mut chip, BOOT0), Ok(()));
        assert_eq!(chip.delays, 5);

        // Never-halting Falcon must fail with Fault::GfwBoot even with stale 0x3ff progress.
        let mut chip = Chip {
            halted_after: GFW_BOOT_POLLS + 1,
            readable_after: 0,
            progress: 0x3ff,
            ..Chip::clean()
        };
        assert_eq!(verify_clean(&mut chip, BOOT0), Err(Fault::GfwBoot(0)));
        assert_eq!(chip.delays, GFW_BOOT_POLLS);

        // Raw MMIO fault words (0xffff_ffff and 0xbadf_ffff) must be rejected before field checks.
        for fault_word in [u32::MAX, 0xbadf_ffff] {
            let mut chip = Chip {
                readable_after: 0,
                progress: fault_word,
                ..Chip::clean()
            };
            assert_eq!(
                verify_clean(&mut chip, BOOT0),
                Err(Fault::MmioFault {
                    offset: GFW_BOOT_PROGRESS,
                    observed: fault_word,
                })
            );
            assert_eq!(chip.delays, 0);
        }
        let mut chip = Chip {
            boot0: u32::MAX,
            ..Chip::clean()
        };
        assert_eq!(
            verify_clean(&mut chip, BOOT0),
            Err(Fault::MmioFault {
                offset: PMC_BOOT_0,
                observed: u32::MAX,
            })
        );
    }

    #[test]
    fn reset_pf_without_gfw_boot_or_readable_registers_is_not_clean() {
        let mut chip = Chip {
            progress: 0x55,
            ..Chip::clean()
        };
        assert_eq!(verify_clean(&mut chip, BOOT0), Err(Fault::GfwBoot(0x55)));
        assert_eq!(chip.delays, GFW_BOOT_POLLS);
        let mut chip = Chip {
            fail: Some(WPR2_ADDR_HI),
            ..Chip::clean()
        };
        assert_eq!(verify_clean(&mut chip, BOOT0), Err(Fault::Read(-5)));
    }
}
