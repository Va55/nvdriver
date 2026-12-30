//! Source-prefix policy on an actually owned GPU, before acquiring an image.
use crate::gpu::GpuLease;
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{registers::RegisterIo, rom_source, RuntimeVariant};
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Unavailable(i32),
    Factory(NvStatus),
    Stage(rom_source::Error),
    /// State already committed before removal was observed; caller retains it.
    Removed {
        error: i32,
        queried: u8,
    },
}
/// # Safety
/// runtime and state belong to the actual owning VBIOS factory. The optional
/// display facts come from that same owned object graph, and its interface is
/// the actual Display3d38+50 register route, retained/synchronized through this
/// call. The GPU operation guard drains removal; producer quiescence and display
/// internal synchronization remain required. This selects no winning image.
pub unsafe fn initialize<D: RegisterIo>(
    owner: &GpuLease,
    runtime: RuntimeVariant,
    state: &mut rom_source::State,
    display: Option<rom_source::Display<'_, D>>,
) -> Result<u8, Error> {
    // SAFETY: Caller upholds the `# Safety` contract above (`owner` is a valid `GpuLease` and
    // calling context does not recursively hold the GPU register lock).
    unsafe {
        let mut boot = owner.lock_register_io().map_err(Error::Unavailable)?;
        let (architecture, implementation) = owner.identity().map_err(Error::Unavailable)?;
        let selection = rom_source::Selection::select(architecture, implementation, runtime)
            .map_err(Error::Factory)?;
        let queried =
            rom_source::initialize(selection, state, &mut boot, display).map_err(Error::Stage)?;
        if let Err(error) = owner.identity() {
            return Err(Error::Removed { error, queried });
        }
        Ok(queried)
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use crate::gpu::{self, KernelGpu, ProbeInfo};
    use core::{ffi::c_void, mem::MaybeUninit};
    use std::vec::Vec;

    unsafe extern "C" {
        fn fixture_pci_create() -> *mut c_void;
        fn fixture_pci_close(pci: *mut c_void) -> i32;
        fn fixture_pci_remove(pci: *mut c_void);
        fn fixture_mmio_enable();
        fn fixture_mmio_disable();
        fn fixture_mmio_set(offset: u64, value: u32);
        fn fixture_register_accesses() -> u32;
        fn fixture_gpu_owner_destroy(owner: *mut c_void);
        fn fixture_gpu_owner_retry(owner: *mut c_void);
        fn fixture_gpu_owner_lock(owner: *mut c_void) -> i32;
        fn fixture_gpu_owner_unlock(owner: *mut c_void);
    }

    struct GpuFixture {
        pci: *mut c_void,
        raw: *mut KernelGpu,
        disable_mmio: bool,
    }

    impl GpuFixture {
        fn new(boot_family: u32, device: u16, init_mmio: bool) -> Self {
            // SAFETY: Single-threaded host test allocates fresh PCI and pinned `KernelGpu`
            // storage with matching `ProbeInfo`.
            unsafe {
                if init_mmio {
                    fixture_mmio_enable();
                }
                let boot0 = boot_family | 0xa1;
                fixture_mmio_set(0, boot0);
                let pci = fixture_pci_create();
                assert!(!pci.is_null());
                let storage = Box::into_raw(Box::new(MaybeUninit::<KernelGpu>::uninit()));
                let info = ProbeInfo {
                    vendor: 0x10de,
                    device,
                    subvendor: 0x10de,
                    subdevice: 0,
                    boot0,
                    boot1: 0,
                    boot42: boot_family,
                };
                assert_eq!(
                    gpu::nv_rs_gpu_prepare_owned(
                        pci,
                        &info,
                        storage.cast(),
                        storage.cast(),
                        Some(fixture_gpu_owner_destroy),
                        Some(fixture_gpu_owner_retry),
                        Some(fixture_gpu_owner_lock),
                        Some(fixture_gpu_owner_unlock),
                    ),
                    0
                );
                Self {
                    pci,
                    raw: storage.cast(),
                    disable_mmio: init_mmio,
                }
            }
        }

        fn lease(&self) -> GpuLease {
            // SAFETY: `self.raw` remains prepared and pinned for the lifetime of `GpuFixture`.
            unsafe { GpuLease::acquire_pinned(self.raw).unwrap() }
        }
    }

    impl Drop for GpuFixture {
        fn drop(&mut self) {
            // SAFETY: Releases the mock GPU and PCI storage once all leases are dropped; skips
            // double-panic during unwinding.
            unsafe {
                gpu::nv_rs_gpu_mark_removed(self.raw);
                fixture_pci_remove(self.pci);
                gpu::nv_rs_gpu_release_driver(self.raw);
                let rc = fixture_pci_close(self.pci);
                if rc == 0 {
                    drop(Box::from_raw(self.raw.cast::<MaybeUninit<KernelGpu>>()));
                } else if !std::thread::panicking() {
                    panic!("fixture_pci_close failed with {rc}");
                }
                if self.disable_mmio {
                    fixture_mmio_disable();
                }
            }
        }
    }

    struct MockDisplayIo {
        capability: u32,
        selector: u32,
        fail: bool,
        remove_gpu_on_selector: *mut KernelGpu,
        reads: Vec<u32>,
    }

    impl RegisterIo for MockDisplayIo {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.reads.push(offset);
            if self.fail {
                return Err(NvStatus(0x40));
            }
            match offset {
                0x625480 => Ok(self.capability),
                0x610630 => {
                    if !self.remove_gpu_on_selector.is_null() {
                        // SAFETY: Atomically marks the test's live `KernelGpu` removed mid-call.
                        unsafe { gpu::nv_rs_gpu_mark_removed(self.remove_gpu_on_selector) };
                    }
                    Ok(self.selector)
                }
                _ => Err(NvStatus(0x56)),
            }
        }

        fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
            Err(NvStatus::NOT_SUPPORTED)
        }
    }

    #[test]
    fn initialize_enforces_factory_selection_and_boot_strap_state_transitions() {
        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5, true);
        let gp106 = GpuFixture::new(0x1360_0000, 0x1c03, false);

        let gv_lease = gv100.lease();
        let gp_lease = gp106.lease();

        // Non-GV100 GPU and non-PfMonolithic runtimes fail Factory without mutating state.
        let untouched = rom_source::State {
            initialized_1728: false,
            gpu_929: 0xa5,
        };
        let mut state = untouched;
        assert_eq!(
            // SAFETY: Test owns mock GP106 lease and local state.
            unsafe {
                initialize::<MockDisplayIo>(
                    &gp_lease,
                    RuntimeVariant::PfMonolithic,
                    &mut state,
                    None,
                )
            },
            Err(Error::Factory(NvStatus::NOT_SUPPORTED))
        );
        assert_eq!(state, untouched);

        for runtime in [RuntimeVariant::PfKernelOnly, RuntimeVariant::Vf] {
            assert_eq!(
                // SAFETY: Test owns mock GV100 lease and local state.
                unsafe { initialize::<MockDisplayIo>(&gv_lease, runtime, &mut state, None) },
                Err(Error::Factory(NvStatus::NOT_SUPPORTED))
            );
            assert_eq!(state, untouched);
        }

        // GV100 PfMonolithic strap=0 commits initialized_1728 while preserving existing gpu_929.
        // SAFETY: Sets mock boot strap register 0x1580 bit 0 clear.
        unsafe { fixture_mmio_set(0x1580, 0x2) };
        assert_eq!(
            // SAFETY: Test owns mock GV100 lease and local state.
            unsafe {
                initialize::<MockDisplayIo>(
                    &gv_lease,
                    RuntimeVariant::PfMonolithic,
                    &mut state,
                    None,
                )
            },
            Ok(0)
        );
        assert_eq!(
            state,
            rom_source::State {
                initialized_1728: true,
                gpu_929: 0xa5,
            }
        );

        // Already-initialized state returns cached gpu_929 without re-reading strap.
        // SAFETY: Changes mock boot strap register 0x1580 and snapshots MMIO access counter.
        let before_cached = unsafe {
            fixture_mmio_set(0x1580, 0x1);
            fixture_register_accesses()
        };
        assert_eq!(
            // SAFETY: Test owns mock GV100 lease and already-initialized state.
            unsafe {
                initialize::<MockDisplayIo>(
                    &gv_lease,
                    RuntimeVariant::PfMonolithic,
                    &mut state,
                    None,
                )
            },
            Ok(0xa5)
        );
        // SAFETY: Confirms the cached path performed zero MMIO reads of strap 0x1580.
        assert_eq!(unsafe { fixture_register_accesses() }, before_cached);

        // Fresh state with strap=1 reads strap once and sets gpu_929 = 1, initialized_1728 = true.
        let mut fresh = rom_source::State::default();
        assert_eq!(
            // SAFETY: Test owns mock GV100 lease and fresh state.
            unsafe {
                initialize::<MockDisplayIo>(
                    &gv_lease,
                    RuntimeVariant::PfMonolithic,
                    &mut fresh,
                    None,
                )
            },
            Ok(1)
        );
        // SAFETY: Confirms the uncached path performed exactly one MMIO read of strap 0x1580.
        assert_eq!(unsafe { fixture_register_accesses() }, before_cached + 1);
        assert_eq!(
            fresh,
            rom_source::State {
                initialized_1728: true,
                gpu_929: 1,
            }
        );
    }

    #[test]
    fn initialize_routes_display_registers_and_reports_removal_states() {
        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5, true);
        let gv_lease = gv100.lease();
        // SAFETY: Sets mock boot strap register 0x1580 bit 0 set.
        unsafe { fixture_mmio_set(0x1580, 0x1) };

        // Display register failure propagates Stage(Register) and leaves state unchanged.
        let mut display_io = MockDisplayIo {
            capability: 1 << 8,
            selector: 7 << 16,
            fail: true,
            remove_gpu_on_selector: core::ptr::null_mut(),
            reads: Vec::new(),
        };
        let mut state = rom_source::State::default();
        assert_eq!(
            // SAFETY: Test owns mock GV100 lease and local Display route.
            unsafe {
                initialize(
                    &gv_lease,
                    RuntimeVariant::PfMonolithic,
                    &mut state,
                    Some(rom_source::Display {
                        disabled_190a: false,
                        child_1a70_present: true,
                        display_ip: 9,
                        interface: &mut display_io,
                    }),
                )
            },
            Err(Error::Stage(rom_source::Error::Register(NvStatus(0x40))))
        );
        assert_eq!(state, rom_source::State::default());
        assert_eq!(display_io.reads, std::vec![0x625480]);

        // Unresolved display_ip >= 64 returns Stage(UnresolvedDisplayBinding).
        display_io.fail = false;
        display_io.reads.clear();
        assert_eq!(
            // SAFETY: Test owns mock GV100 lease and local Display route.
            unsafe {
                initialize(
                    &gv_lease,
                    RuntimeVariant::PfMonolithic,
                    &mut state,
                    Some(rom_source::Display {
                        disabled_190a: false,
                        child_1a70_present: true,
                        display_ip: 64,
                        interface: &mut display_io,
                    }),
                )
            },
            Err(Error::Stage(rom_source::Error::UnresolvedDisplayBinding))
        );
        assert!(display_io.reads.is_empty());

        // Valid display route commits state and returns Ok(1).
        let mut clean_state = rom_source::State::default();
        assert_eq!(
            // SAFETY: Test owns mock GV100 lease and local Display route.
            unsafe {
                initialize(
                    &gv_lease,
                    RuntimeVariant::PfMonolithic,
                    &mut clean_state,
                    Some(rom_source::Display {
                        disabled_190a: false,
                        child_1a70_present: true,
                        display_ip: 9,
                        interface: &mut display_io,
                    }),
                )
            },
            Ok(1)
        );
        assert_eq!(display_io.reads, std::vec![0x625480, 0x610630]);
        assert_eq!(
            clean_state,
            rom_source::State {
                initialized_1728: true,
                gpu_929: 1,
            }
        );

        // Mid-operation GPU removal commits state and returns Error::Removed with queried value.
        display_io.reads.clear();
        display_io.remove_gpu_on_selector = gv100.raw;
        assert_eq!(
            // SAFETY: Test owns mock GV100 lease and simulates removal during display read.
            unsafe {
                initialize(
                    &gv_lease,
                    RuntimeVariant::PfMonolithic,
                    &mut state,
                    Some(rom_source::Display {
                        disabled_190a: false,
                        child_1a70_present: true,
                        display_ip: 9,
                        interface: &mut display_io,
                    }),
                )
            },
            Err(Error::Removed {
                error: -19,
                queried: 1,
            })
        );
        assert_eq!(display_io.reads, std::vec![0x625480, 0x610630]);
        assert_eq!(
            state,
            rom_source::State {
                initialized_1728: true,
                gpu_929: 1,
            }
        );

        // Subsequent initialize on an already-removed GPU fails Unavailable(-19).
        let mut after_remove = rom_source::State::default();
        assert_eq!(
            // SAFETY: Verifies already-removed GPU returns Unavailable(-19).
            unsafe {
                initialize::<MockDisplayIo>(
                    &gv_lease,
                    RuntimeVariant::PfMonolithic,
                    &mut after_remove,
                    None,
                )
            },
            Err(Error::Unavailable(-19))
        );
        assert_eq!(after_remove, rom_source::State::default());
    }
}
