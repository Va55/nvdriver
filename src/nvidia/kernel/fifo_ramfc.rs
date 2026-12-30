//! Concrete selected RAMFC writes into the actual owned SmallVm instance.
//! Preparation is not GPU activation. BAR2/GR owners remain required at submit.
use crate::{
    fifo_memory::FifoMemory,
    gpu::GpuLease,
    small_vm::{self, Role, SmallVm},
};
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    fifo::{self, RamfcParameters},
    mmu::ramin::Word,
};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    ForeignGpu,
    Argument,
    Vm(small_vm::Error),
    Policy(fifo::Error),
    Partial {
        policy: fifo::Error,
        memory: small_vm::Error,
    },
}
/// Actual software-timeslice registration and registered engine/runlist lookup.
/// These are required owner operations, never constant-success defaults.
pub trait Policy {
    fn register_timeslice(&mut self) -> Result<NvStatus, NvStatus>;
    fn resolve_copy_engine_runlist(&mut self) -> Result<NvStatus, NvStatus>;
}
fn commit_image(vm: &mut SmallVm, image: &[u8]) -> Result<(), small_vm::Error> {
    let mut batch = [Word {
        offset: 0,
        value: 0,
    }; 5];
    let mut count = 0;
    // Match028300's512-byte reset and selected mutations, plus only its three
    // extra words. VM200/204/208/20c/21c and all subcontext tables stay untouched.
    for offset in (0..0x200).step_by(4).chain([0x218, 0x220, 0x224]) {
        batch[count] = Word {
            offset: offset as u32,
            value: nv_rs_core::le::idx::u32(image, offset),
        };
        count += 1;
        if count == 5 {
            vm.commit_ramfc(&batch)?;
            count = 0;
        }
    }
    if count != 0 {
        vm.commit_ramfc(&batch[..count])?;
    }
    Ok(())
}
struct Services<'a, P> {
    vm: &'a mut SmallVm,
    policy: &'a mut P,
    memory_error: Option<small_vm::Error>,
    attempted: bool,
}
impl<P: Policy> fifo::RamfcServices for Services<'_, P> {
    fn register_timeslice(&mut self) -> Result<NvStatus, NvStatus> {
        self.policy.register_timeslice()
    }
    fn resolve_copy_engine_runlist(&mut self) -> Result<NvStatus, NvStatus> {
        self.policy.resolve_copy_engine_runlist()
    }
    fn flush_system_memory(&mut self, image: &[u8]) -> Result<NvStatus, NvStatus> {
        self.attempted = true;
        match commit_image(self.vm, image) {
            Ok(()) => Ok(NvStatus::OK),
            Err(error) => {
                self.memory_error = Some(error);
                Err(NvStatus(0x40))
            }
        }
    }
}
/// Construct selected RAMFC bytes and commit them through actual DMA-owned
/// instance transactions. Failure retains VM/instance storage and partial bytes.
/// The GP ring must be the real4K Gpfifo role in this same owner.
pub fn initialize(
    vm: &mut SmallVm,
    gpu: &GpuLease,
    p: RamfcParameters,
    policy: &mut impl Policy,
) -> Result<fifo::RamfcCompletion, Error> {
    if !vm.matches_gpu(gpu) {
        return Err(Error::ForeignGpu);
    }
    if p.gpfifo_va != vm.gpu_va(Role::Gpfifo).map_err(Error::Vm)? || p.gpfifo_entries > 512 {
        return Err(Error::Argument);
    }
    let mut image = [0u8; 0x228];
    vm.read_instance(0, &mut image).map_err(Error::Vm)?;
    let mut services = Services {
        vm,
        policy,
        memory_error: None,
        attempted: false,
    };
    let result = fifo::initialize_ramfc(&mut image, p, &mut services);
    if let Err(policy) = result {
        // The original mutates its actual instance before policy/lookup errors.
        // Preserve these concrete partial bytes; a failed transaction marks the
        // actual VM Failed and both error causes remain observable.
        if !services.attempted {
            services.memory_error = commit_image(services.vm, &image).err();
        }
        return Err(match services.memory_error {
            Some(memory) => Error::Partial { policy, memory },
            None => Error::Policy(policy),
        });
    }
    if let Some(memory) = services.memory_error {
        return Err(Error::Vm(memory));
    }
    result.map_err(Error::Policy)
}
/// Original019368→027749: apply the actual same-GPU USERD descriptor after
/// RAMFC initialization. Runlist USERD fields do not replace these two words.
pub fn bind_userd(vm: &mut SmallVm, gpu: &GpuLease, memory: &FifoMemory) -> Result<(), Error> {
    if !vm.matches_gpu(gpu) || !memory.matches_gpu(gpu) {
        return Err(Error::ForeignGpu);
    }
    let address = memory.userd_address().map_err(|_| Error::Argument)?;
    let words = fifo::userd_words(address, nv_rs_core::mmu::ramin::Aperture::SystemCoherent)
        .map_err(Error::Policy)?;
    vm.commit_ramfc(&[
        Word {
            offset: 8,
            value: words[0],
        },
        Word {
            offset: 12,
            value: words[1],
        },
    ])
    .map_err(Error::Vm)
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use crate::{
        gpu::{self, KernelGpu, ProbeInfo},
        small_vm::{Layout, Program},
    };
    use core::{ffi::c_void, mem::MaybeUninit};

    unsafe extern "C" {
        fn fixture_pci_create() -> *mut c_void;
        fn fixture_pci_close(pci: *mut c_void) -> i32;
        fn fixture_pci_remove(pci: *mut c_void);
        fn fixture_mmio_enable();
        fn fixture_mmio_disable();
        fn fixture_mmio_set(offset: u64, value: u32);
        fn fixture_gpu_owner_destroy(owner: *mut c_void);
        fn fixture_gpu_owner_retry(owner: *mut c_void);
        fn fixture_gpu_owner_lock(owner: *mut c_void) -> i32;
        fn fixture_gpu_owner_unlock(owner: *mut c_void);
        fn fixture_live_dma() -> u32;
    }

    struct GpuFixture {
        pci: *mut c_void,
        raw: *mut KernelGpu,
        disable_mmio: bool,
    }

    impl GpuFixture {
        fn new(boot_family: u32, device: u16, init_mmio: bool) -> Self {
            // SAFETY: Single-threaded host test allocates fresh PCI and pinned `KernelGpu`
            // storage with matching `ProbeInfo` and probe identity.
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
                assert_eq!(
                    gpu::nv_rs_gpu_set_probe_identity(storage.cast(), 0, 1, 0, 0, 0),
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

    struct MockPolicy {
        timeslice: Result<NvStatus, NvStatus>,
        ce_runlist: Result<NvStatus, NvStatus>,
        timeslice_calls: u32,
        ce_calls: u32,
    }

    impl Policy for MockPolicy {
        fn register_timeslice(&mut self) -> Result<NvStatus, NvStatus> {
            self.timeslice_calls += 1;
            self.timeslice
        }

        fn resolve_copy_engine_runlist(&mut self) -> Result<NvStatus, NvStatus> {
            self.ce_calls += 1;
            self.ce_runlist
        }
    }

    fn make_vm(gpu: &GpuFixture) -> SmallVm {
        let layout = Layout::from_base(0x10_0000).unwrap();
        let program = Program {
            code: &[1, 2, 3, 4],
            constants: &[],
            output_initial: &[],
            qmd: &[],
        };
        // SAFETY: Test owns mock GV100 GPU lease and matching PCI handle.
        match unsafe { SmallVm::prepare(gpu.lease(), gpu.pci, layout, program) } {
            Ok(vm) => vm,
            Err(f) => panic!("SmallVm::prepare failed: {:?}", f.error),
        }
    }

    fn base_params(gpfifo_va: u64) -> RamfcParameters {
        RamfcParameters {
            gpfifo_va,
            gpfifo_entries: 512,
            channel_id: 7,
            veid: 3,
            device_mask: 0,
            default_device: 1,
            acquire_timeout_ms: 0,
            acquire_timeout_enabled: false,
            privileged: true,
            flag_3f9: true,
            engine_mode_84c: Some(2),
            method_buffer: Some(0x0000_0001_2345_0000),
        }
    }

    struct VmGuard(SmallVm);

    impl core::ops::Deref for VmGuard {
        type Target = SmallVm;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl core::ops::DerefMut for VmGuard {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.0
        }
    }

    impl Drop for VmGuard {
        fn drop(&mut self) {
            if self.0.phase() == Ok(crate::small_vm::Phase::Frozen) {
                // SAFETY: Host mock has no GPU hardware consumer; thaw before closing on unwind.
                let _ = unsafe { self.0.thaw_after_gpu_quiescence() };
            }
            let _ = self.0.close();
        }
    }

    struct MemGuard(FifoMemory);

    impl core::ops::Deref for MemGuard {
        type Target = FifoMemory;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl core::ops::DerefMut for MemGuard {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.0
        }
    }

    impl Drop for MemGuard {
        fn drop(&mut self) {
            let _ = self.0.close();
        }
    }

    #[test]
    fn initialize_validates_inputs_preserves_vm_words_and_commits_partial_policy_errors() {
        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5, true);
        let other = GpuFixture::new(0x1400_0000, 0x1db5, false);
        let gv_lease = gv100.lease();
        let other_lease = other.lease();

        let mut vm = VmGuard(make_vm(&gv100));
        let gpfifo_va = vm.gpu_va(Role::Gpfifo).unwrap();

        // Snapshot VM-owned instance words (0x200..0x210 and 0x21c) before any RAMFC write.
        let mut vm_words_before = [0u8; 0x20];
        vm.read_instance(0x200, &mut vm_words_before).unwrap();

        let mut policy = MockPolicy {
            timeslice: Ok(NvStatus(0x33)),
            ce_runlist: Ok(NvStatus::OK),
            timeslice_calls: 0,
            ce_calls: 0,
        };

        // Foreign GPU, wrong GPFIFO VA, and >512 GPFIFO entries are rejected before policy calls.
        assert_eq!(
            initialize(&mut vm, &other_lease, base_params(gpfifo_va), &mut policy),
            Err(Error::ForeignGpu)
        );
        assert_eq!(
            initialize(
                &mut vm,
                &gv_lease,
                base_params(gpfifo_va + 4096),
                &mut policy
            ),
            Err(Error::Argument)
        );
        let mut too_many = base_params(gpfifo_va);
        too_many.gpfifo_entries = 1024;
        assert_eq!(
            initialize(&mut vm, &gv_lease, too_many, &mut policy),
            Err(Error::Argument)
        );
        assert_eq!((policy.timeslice_calls, policy.ce_calls), (0, 0));

        // Successful initialize sets CE-valid bit at 0xac, preserves non-OK timeslice_status,
        // and keeps VM-owned words intact.
        let mut image = [0u8; 0x228];
        assert_eq!(
            initialize(&mut vm, &gv_lease, base_params(gpfifo_va), &mut policy),
            Ok(fifo::RamfcCompletion {
                timeslice_status: NvStatus(0x33),
                flush_status: NvStatus::OK,
            })
        );
        assert_eq!((policy.timeslice_calls, policy.ce_calls), (1, 1));
        vm.read_instance(0, &mut image).unwrap();
        assert_eq!(nv_rs_core::le::idx::u32(&image, 0xac) & 0x20000, 0x20000);
        assert_eq!(nv_rs_core::le::idx::u32(&image, 0x48), gpfifo_va as u32);
        assert_eq!(nv_rs_core::le::idx::u32(&image, 0xe4), 0x20);
        assert_eq!(nv_rs_core::le::idx::u32(&image, 0xfc), 3 << 8);
        assert_eq!(nv_rs_core::le::idx::u32(&image, 0x218) & 0x3f, 3);
        assert_eq!(&image[0x200..0x210], &vm_words_before[0..0x10]);
        assert_eq!(&image[0x21c..0x220], &vm_words_before[0x1c..0x20]);

        // Policy failure in resolve_copy_engine_runlist commits the newly encoded partial RAMFC
        // bytes (distinct from the prior run), clears the previously set 0xac CE-valid bit, and
        // leaves VM-owned words untouched.
        let mut failing_params = base_params(gpfifo_va);
        failing_params.channel_id = 19;
        failing_params.veid = 5;
        failing_params.method_buffer = Some(0x0000_0002_6789_0000);
        policy.ce_runlist = Ok(NvStatus(0x56));
        assert_eq!(
            initialize(&mut vm, &gv_lease, failing_params, &mut policy),
            Err(Error::Policy(fifo::Error::Executed(NvStatus(0x56))))
        );
        assert_eq!((policy.timeslice_calls, policy.ce_calls), (2, 2));
        vm.read_instance(0, &mut image).unwrap();
        assert_eq!(nv_rs_core::le::idx::u32(&image, 0x10), 0xface);
        assert_eq!(nv_rs_core::le::idx::u32(&image, 0xe8), 19);
        assert_eq!(nv_rs_core::le::idx::u32(&image, 0xfc), 5 << 8);
        assert_eq!(nv_rs_core::le::idx::u32(&image, 0x218) & 0x3f, 5);
        assert_eq!(nv_rs_core::le::idx::u32(&image, 0xac) & 0x20000, 0);
        assert_eq!(nv_rs_core::le::idx::u32(&image, 0x220), 0x6789_0000);
        assert_eq!(nv_rs_core::le::idx::u32(&image, 0x224), 0x0000_0002);
        assert_eq!(&image[0x200..0x210], &vm_words_before[0..0x10]);
        assert_eq!(&image[0x21c..0x220], &vm_words_before[0x1c..0x20]);

        // Frozen VM rejects initialize with Error::Vm(small_vm::Error::State).
        assert_eq!(vm.freeze(), Ok(()));
        assert_eq!(
            initialize(&mut vm, &gv_lease, base_params(gpfifo_va), &mut policy),
            Err(Error::Vm(small_vm::Error::State))
        );
        // SAFETY: Single-threaded host mock has no GPU hardware consumer touching the frozen VM.
        let thawed = unsafe { vm.thaw_after_gpu_quiescence() };
        assert_eq!(thawed, Ok(()));
        assert_eq!(vm.close(), Ok(()));
        // SAFETY: `fixture_live_dma` reads a plain single-threaded test counter.
        let live_dma = unsafe { fixture_live_dma() };
        assert_eq!(live_dma, 0);
    }

    fn make_mem(gpu: &GpuFixture) -> MemGuard {
        // SAFETY: Single-threaded host test owns `gpu`'s lease and matching mock PCI handle.
        let prepared = unsafe { FifoMemory::prepare(gpu.lease(), gpu.pci, 32) };
        MemGuard(match prepared {
            Ok(mem) => mem,
            Err(f) => panic!("FifoMemory::prepare failed: {:?}", f.error),
        })
    }

    #[test]
    fn bind_userd_validates_ownership_and_commits_userd_words() {
        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5, true);
        let other = GpuFixture::new(0x1400_0000, 0x1db5, false);
        let gv_lease = gv100.lease();
        let other_lease = other.lease();

        let mut vm = VmGuard(make_vm(&gv100));
        let mut memory = make_mem(&gv100);
        let mut other_mem = make_mem(&other);

        // Foreign VM (matching memory/lease on `other`) and foreign FifoMemory (matching VM/lease
        // on `gv100`) are each rejected independently.
        assert_eq!(
            bind_userd(&mut vm, &other_lease, &other_mem),
            Err(Error::ForeignGpu)
        );
        assert_eq!(
            bind_userd(&mut vm, &gv_lease, &other_mem),
            Err(Error::ForeignGpu)
        );

        // Same-GPU bind_userd writes exact USERD descriptor words to instance offsets 8 and 12.
        let expected = fifo::userd_words(
            memory.userd_address().unwrap(),
            nv_rs_core::mmu::ramin::Aperture::SystemCoherent,
        )
        .unwrap();
        assert_eq!(bind_userd(&mut vm, &gv_lease, &memory), Ok(()));
        let mut words = [0u8; 8];
        vm.read_instance(8, &mut words).unwrap();
        assert_eq!(nv_rs_core::le::idx::u32(&words, 0), expected[0]);
        assert_eq!(nv_rs_core::le::idx::u32(&words, 4), expected[1]);

        // Closed FifoMemory no longer matches GPU -> ForeignGpu.
        assert_eq!(memory.close(), Ok(()));
        assert_eq!(
            bind_userd(&mut vm, &gv_lease, &memory),
            Err(Error::ForeignGpu)
        );

        assert_eq!(other_mem.close(), Ok(()));
        assert_eq!(vm.close(), Ok(()));
        // SAFETY: Confirms all DMA allocations were released.
        assert_eq!(unsafe { fixture_live_dma() }, 0);
    }
}
