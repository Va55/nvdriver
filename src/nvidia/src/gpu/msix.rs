//! Closed 580 PCI MSI-X admission before the GPU object is constructed.
use crate::gpu::bar0_poll::is_pri_fault_word;
use crate::gpu::registry_options::{assignments, parse_number, parse_pci_address, strip_spaces};
use crate::hypervisor::HypervisorType;
use crate::{gpu::gv100::load::access::PciAddress, hardware::BootRegisters};
use nv_rs_abi::NvStatus;

const KEY: &[u8] = b"EnableMSI";

/// `NV_PGC6_AON_SECURE_SCRATCH_GROUP_05_PRIV_LEVEL_MASK`: bit 0 set once FWSEC lets software read `GFW_BOOT`.
pub const GFW_BOOT_PLM: u32 = 0x11_8128;
/// `NV_PGC6_AON_SECURE_SCRATCH_GROUP_05_0_GFW_BOOT`: bits 7:0 are 0xff when the boot after a reset has completed.
pub const GFW_BOOT: u32 = 0x11_8234;

/// Effective load-time EnableMSI for the retained PCI function. The global
/// option parser updates the named module parameter before writing it to RM.
/// The per-device parser writes registry keys whose lookup folds ASCII case.
pub fn startup_msi(parameter: u32, global: &[u8], per_device: &[u8], device: PciAddress) -> u32 {
    let mut value = parameter;
    for (name, option) in assignments(global) {
        if strip_spaces(name).eq(KEY.iter().copied()) {
            value = parse_number(&mut strip_spaces(option).peekable(), 0).0;
        }
    }
    let mut matches_device = false;
    for (name, option) in assignments(per_device) {
        if strip_spaces(name).eq(b"pci".iter().copied()) {
            matches_device = parse_pci_address(option) == Some(device);
        } else if matches_device
            && strip_spaces(name)
                .map(|byte| byte.to_ascii_lowercase())
                .eq(b"enablemsi".iter().copied())
        {
            value = parse_number(&mut strip_spaces(option).peekable(), 0).0;
        }
    }
    value
}

pub trait Io {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus>;
    fn delay_1ms(&mut self) -> Result<(), NvStatus>;
    fn boot_timeout(&mut self, last_progress: u8) -> Result<(), NvStatus>;
}

fn read_checked<I: Io>(io: &mut I, offset: u32) -> Result<u32, NvStatus> {
    let value = io.read32(offset)?;
    if is_pri_fault_word(value) {
        return Err(crate::rmapi::status::INVALID_STATE);
    }
    Ok(value)
}

/// Original _nv031457rm and _nv030942rm. The caller supplies the actual
/// hypervisor classification.
pub fn admit<I: Io>(
    io: &mut I,
    boot: BootRegisters,
    hypervisor_type: HypervisorType,
) -> Result<bool, NvStatus> {
    let architecture = (boot.boot42 >> 24) & 0x3f;
    let vgpu = (boot.boot1 >> 16) & 3;
    if hypervisor_type == HypervisorType::Unknown
        || vgpu != 0
        || !matches!(architecture, 0x17 | 0x19)
    {
        return Ok(true);
    }

    let mut progress = 0;
    for _ in 0..0x802 {
        progress = if read_checked(io, GFW_BOOT_PLM)? & 1 != 0 {
            read_checked(io, GFW_BOOT)? as u8
        } else {
            0
        };
        if progress == u8::MAX {
            return Ok(read_checked(io, 0x8841c)? & (1 << 29) == 0);
        }
        io.delay_1ms()?;
    }
    io.boot_timeout(progress)?;
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEVICE: PciAddress = PciAddress {
        domain: 0,
        bus: 0x1a,
        slot: 0,
        function: 0,
    };

    #[test]
    fn global_named_parameter_and_pci_registry_have_original_precedence() {
        assert_eq!(startup_msi(1, b"", b"", DEVICE), 1);
        assert_eq!(startup_msi(0, b"enablemsi=1", b"", DEVICE), 0);
        assert_eq!(
            startup_msi(0, b"EnableMSI=2;Enable MSI=0x100000001", b"", DEVICE),
            1
        );
        assert_eq!(
            startup_msi(
                1,
                b"EnableMSI=0",
                b"EnableMSI=6; pci = 1a:0; enablemsi=010; pci=0000:1a:00.1;EnableMSI=3",
                DEVICE,
            ),
            8
        );
        assert_eq!(
            startup_msi(
                0,
                b"",
                b"pci=1a:0;enablemsi=2;pci=1a:00.7;EnableMSI=5;pci=0000:1a:00.0;EnableMSI=1x",
                DEVICE,
            ),
            1
        );
    }

    #[test]
    fn invalid_selectors_reset_matching_and_malformed_assignments_are_skipped() {
        for selector in [b"pci=bad".as_slice(), b"pci=1a:00.8", b"pci=1a:00.00"] {
            assert_eq!(startup_msi(3, b"", selector, DEVICE), 3);
        }
        assert_eq!(
            startup_msi(
                3,
                b"EnableMSI=7=8; EnableMSI=\x0b",
                b"pci=1a:0;EnableMSI=2;pci=1a:00.8;EnableMSI=0",
                DEVICE
            ),
            2
        );
        assert_eq!(startup_msi(3, b"", b"pci=1a:0;pci=;EnableMSI=0", DEVICE), 0);
        // Prefix parsing and narrowed bus/slot arguments match the original.
        assert_eq!(
            startup_msi(3, b"", b"pci=0:11a:100suffix.0;EnableMSI=0", DEVICE),
            0
        );
    }

    struct Fixture {
        reads: [u32; 8],
        count: usize,
        delays: u32,
        never_ready: bool,
        hidden: bool,
        timeout: Option<u8>,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                reads: [0; 8],
                count: 0,
                delays: 0,
                never_ready: false,
                hidden: false,
                timeout: None,
            }
        }
    }

    impl Io for Fixture {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if self.count < self.reads.len() {
                self.reads[self.count] = offset;
            }
            self.count += 1;
            match offset {
                0x118128 => Ok(u32::from(self.delays != 0)),
                0x118234 => Ok(if self.never_ready { 0x55 } else { 0x10ff }),
                0x8841c => Ok(u32::from(self.hidden) << 29),
                _ => panic!("unexpected offset"),
            }
        }

        fn delay_1ms(&mut self) -> Result<(), NvStatus> {
            self.delays += 1;
            Ok(())
        }

        fn boot_timeout(&mut self, last_progress: u8) -> Result<(), NvStatus> {
            self.timeout = Some(last_progress);
            Ok(())
        }
    }

    fn boot(arch: u32, vgpu: u32) -> BootRegisters {
        BootRegisters {
            boot0: 0,
            boot1: vgpu << 16,
            boot42: arch << 24,
        }
    }

    #[test]
    fn checks_only_real_ga100_and_ad100_in_a_detected_guest() {
        let mut io = Fixture::new();
        for (registers, hypervisor) in [
            (boot(0x17, 0), HypervisorType::Unknown),
            (boot(0x17, 2), HypervisorType::Xen),
            (boot(0x14, 0), HypervisorType::Xen),
        ] {
            assert_eq!(admit(&mut io, registers, hypervisor), Ok(true));
        }
        assert_eq!(io.count, 0);

        for (arch, hidden) in [(0x17, false), (0x19, true)] {
            let mut io = Fixture::new();
            io.hidden = hidden;
            assert_eq!(
                admit(&mut io, boot(arch, 0), HypervisorType::Xen),
                Ok(!hidden)
            );
            assert_eq!(
                &io.reads[..io.count],
                &[0x118128, 0x118128, 0x118234, 0x8841c]
            );
            assert_eq!(io.delays, 1);
        }
    }

    #[test]
    fn timeout_exhausts_exact_original_poll_budget_and_reports_last_progress() {
        let mut io = Fixture::new();
        io.never_ready = true;
        assert_eq!(
            admit(&mut io, boot(0x17, 0), HypervisorType::Xen),
            Ok(false)
        );
        assert_eq!(io.delays, 0x802);
        assert_eq!(io.count, 0x802 * 2 - 1);
        assert_eq!(io.timeout, Some(0x55));
    }

    #[test]
    fn admit_fails_closed_on_pri_fault_and_bus_loss_without_spinning() {
        struct FaultIo {
            plm: u32,
            gfw: u32,
            misc: u32,
            delays: u32,
            timed_out: bool,
        }
        impl Io for FaultIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                Ok(match offset {
                    GFW_BOOT_PLM => self.plm,
                    GFW_BOOT => self.gfw,
                    0x8841c => self.misc,
                    _ => panic!("unexpected offset"),
                })
            }
            fn delay_1ms(&mut self) -> Result<(), NvStatus> {
                self.delays += 1;
                Ok(())
            }
            fn boot_timeout(&mut self, _last_progress: u8) -> Result<(), NvStatus> {
                self.timed_out = true;
                Ok(())
            }
        }

        let inv = crate::rmapi::status::INVALID_STATE;
        for bad in [u32::MAX, 0xbad0_0000, 0xbadf_5001, 0xbadf_50ff] {
            for (plm, gfw, misc) in [(bad, 0xff, 0), (1, bad, 0), (1, 0xff, bad)] {
                let mut io = FaultIo {
                    plm,
                    gfw,
                    misc,
                    delays: 0,
                    timed_out: false,
                };
                assert_eq!(admit(&mut io, boot(0x17, 0), HypervisorType::Xen), Err(inv));
                assert_eq!(io.delays, 0);
                assert!(!io.timed_out);
            }
        }
    }
}
