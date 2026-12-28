//! Operation-scoped clock software-object transport. Every image and provider
//! is retained by ClockStore; only this scoped view borrows the register guard.
use crate::gpu::{GpuLease, LockedGpuRegisters};
use core::num::{NonZeroU32, NonZeroU64};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{
    clock_factory::RegistryValue,
    clock_inputs::{CacheServices, ObjectOwner, PartitionIo, PartitionOwners},
    clock_level::{Images, Io},
    clock_level_memory::{Memory, Role},
    clock_registry::Policy,
    gv100::power::FusePolicy,
    registers::RegisterIo,
};
const INVALID: NvStatus = NvStatus(0x40);
/// # Safety
/// Providers own independently constructed Rust HAL/registry/diagnostic state
/// for the retained GPU; no original-driver heap or native C++ owner is used.
/// They must not invent absent facts, reacquire the already-held operation
/// mutex, escape borrowed memory/registers, sleep while holding an IRQ lock,
/// unwind, or change the caller's process/IRQ context. Their destructor runs
/// before GPU/module release and must preserve that execution context.
/// FUSE routing and access/power guards must be resolved for the actual owner;
/// a nonzero image method identity alone does not establish those prerequisites.
pub unsafe trait Providers: 'static {
    fn owner_key(&self) -> NonZeroU32;
    fn matches_gpu(&self, gpu: &GpuLease) -> bool;
    fn fuse_query_118(
        &mut self,
        memory: &mut Memory<'_, '_>,
        registers: &mut LockedGpuRegisters,
        gpu: u64,
        fuse: ObjectOwner,
        method: u64,
        key: u32,
    ) -> Result<FusePolicy, NvStatus>;
    fn memory_engine_mask_8c0(
        &mut self,
        memory: &mut Memory<'_, '_>,
        registers: &mut LockedGpuRegisters,
        gpu: u64,
        memory_system: ObjectOwner,
        method: u64,
    ) -> Result<u64, NvStatus>;
    fn rm_clk2_enable(
        &mut self,
        memory: &mut Memory<'_, '_>,
        gpu: u64,
    ) -> Result<RegistryValue, NvStatus>;
    fn log_047868(&mut self, memory: &mut Memory<'_, '_>, args: &[u64]) -> Result<(), NvStatus>;
    fn log_047869(&mut self, memory: &mut Memory<'_, '_>, args: &[u64]) -> Result<(), NvStatus>;
    fn diagnostic_046745(&mut self, memory: &mut Memory<'_, '_>, site: u32)
        -> Result<(), NvStatus>;
    fn diagnostic_046747(
        &mut self,
        memory: &mut Memory<'_, '_>,
        status: NvStatus,
        site: u32,
    ) -> Result<(), NvStatus>;
    fn clock_assert_020158(&mut self, memory: &mut Memory<'_, '_>) -> Result<(), NvStatus>;
}
pub(super) struct Transport<'a, 'regions, 'images, P: Providers> {
    pub memory: Memory<'regions, 'images>,
    pub providers: &'a mut P,
    pub registers: &'a mut LockedGpuRegisters,
    pub gpu: u64,
    pub errno: Option<i32>,
}
impl<P: Providers> PartitionIo for Transport<'_, '_, '_, P> {
    fn gpu_owner(&self) -> NonZeroU32 {
        self.memory.owner()
    }
    fn fuse_query_118(&mut self, fuse: ObjectOwner, key: u32) -> Result<FusePolicy, NvStatus> {
        if fuse.gpu != self.memory.owner() {
            return Err(INVALID);
        }
        self.memory
            .validate_region(fuse.identity.get(), 0x120, Role::Other, false)?;
        let method = self.memory.load(fuse.identity.get() + 0x118, 64)?;
        if method == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        self.providers.fuse_query_118(
            &mut self.memory,
            self.registers,
            self.gpu,
            fuse,
            method,
            key,
        )
    }
    fn bus_count_664(&mut self, bus: ObjectOwner) -> Result<u32, NvStatus> {
        if bus.gpu != self.memory.owner() {
            return Err(INVALID);
        }
        self.memory
            .validate_region(bus.identity.get(), 0x668, Role::Other, false)?;
        Ok(self.memory.load(bus.identity.get() + 0x664, 32)? as u32)
    }
    fn query_failure_diagnostic(&mut self, status: NvStatus) -> Result<(), NvStatus> {
        self.providers.log_047869(
            &mut self.memory,
            &[0xe461ce3, 0x3e1000, u64::from(status.0)],
        )?;
        self.providers
            .diagnostic_046747(&mut self.memory, status, 0x3e)
    }
    fn zero_count_diagnostic(&mut self) -> Result<(), NvStatus> {
        self.providers
            .log_047869(&mut self.memory, &[0xe461ce3, 0x450000])?;
        self.providers.diagnostic_046745(&mut self.memory, 0x45)
    }
}
impl<P: Providers> CacheServices for Transport<'_, '_, '_, P> {
    fn capture_partition_owners(&mut self) -> Result<PartitionOwners, NvStatus> {
        let key = self.memory.owner();
        let fuse = self.memory.load(self.gpu + 0x1e78, 64)?;
        let bus = self.memory.load(self.gpu + 0x1f78, 64)?;
        PartitionOwners::bind(
            key,
            ObjectOwner {
                gpu: key,
                identity: NonZeroU64::new(fuse).ok_or(INVALID)?,
            },
            ObjectOwner {
                gpu: key,
                identity: NonZeroU64::new(bus).ok_or(INVALID)?,
            },
        )
    }
    fn memory_engine_mask_8c0(&mut self) -> Result<u64, NvStatus> {
        let address = self.memory.load(self.gpu + 0x1ec0, 64)?;
        self.memory
            .validate_region(address, 0x8c8, Role::MemorySystem, false)?;
        let method = self.memory.load(address + 0x8c0, 64)?;
        if method == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let owner = ObjectOwner {
            gpu: self.memory.owner(),
            identity: NonZeroU64::new(address).ok_or(INVALID)?,
        };
        self.providers.memory_engine_mask_8c0(
            &mut self.memory,
            self.registers,
            self.gpu,
            owner,
            method,
        )
    }
    fn cache_query_failure_diagnostic(&mut self, _status: NvStatus) -> Result<(), NvStatus> {
        self.providers
            .log_047869(&mut self.memory, &[0xe02019b, 0x2780000])?;
        self.providers.diagnostic_046745(&mut self.memory, 0x278)
    }
}
impl<P: Providers> RegisterIo for Transport<'_, '_, '_, P> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        // The selected complete020153 body reads exactly this strap offset.
        if offset != 0x101000 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        self.registers.read(offset).map_err(|error| {
            self.errno = Some(error);
            NvStatus::NOT_SUPPORTED
        })
    }
    fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
}
impl<P: Providers> Io for Transport<'_, '_, '_, P> {
    fn validate_images(
        &mut self,
        images: Images,
        _level: nv_rs_core::gpu::clock_factory::Level,
    ) -> Result<(), NvStatus> {
        if self.providers.owner_key() != self.memory.owner() || images.gpu != self.gpu {
            return Err(INVALID);
        }
        self.memory
            .validate_region(images.gpu, 0x1f80, Role::Gpu, false)?;
        self.memory
            .validate_region(images.clock, 0x1304, Role::ClockManager, false)?;
        self.memory
            .validate_region(images.cache, 0x2a491, Role::Pool, true)?;
        self.memory
            .validate_region(images.level, 0x5370, Role::Pool, true)?;
        if let Some(parent) = images.parent {
            self.memory
                .validate_region(parent, 0x5370, Role::Pool, false)?;
        }
        let memory = self.memory.load(images.gpu + 0x1ec0, 64)?;
        self.memory
            .validate_region(memory, 0x4388, Role::MemorySystem, false)
    }
    fn load(&mut self, address: u64, width: u8) -> Result<u64, NvStatus> {
        self.memory.load(address, width)
    }
    fn store(&mut self, address: u64, width: u8, value: u64) -> Result<(), NvStatus> {
        self.memory.store(address, width, value)
    }
    fn table_lookup_020418(&mut self, clock: u64, index: u32) -> Result<Option<u64>, NvStatus> {
        self.memory
            .validate_region(clock, 0x818, Role::ClockManager, false)?;
        let offset = u64::from(index)
            .checked_mul(8)
            .and_then(|offset| offset.checked_add(0x810))
            .and_then(|offset| clock.checked_add(offset))
            .ok_or(INVALID)?;
        let mut pointer = self.memory.load(offset, 64)?;
        if pointer == 0 {
            pointer = self.memory.load(clock + 0x810, 64)?;
        }
        if pointer == 0 {
            self.providers
                .log_047869(&mut self.memory, &[0xe22393e, 0x41b1000, u64::from(index)])?;
            return Ok(None);
        }
        self.memory
            .validate_region(pointer, 1, Role::Table, false)?;
        Ok(Some(pointer))
    }
    fn log_047869(&mut self, args: &[u64]) -> Result<(), NvStatus> {
        self.providers.log_047869(&mut self.memory, args)
    }
    fn diagnostic_046745(&mut self, site: u32) -> Result<(), NvStatus> {
        self.providers.diagnostic_046745(&mut self.memory, site)
    }
    fn clock_assert_020158(&mut self) -> Result<(), NvStatus> {
        self.providers.clock_assert_020158(&mut self.memory)
    }
}
impl<P: Providers> Policy for Transport<'_, '_, '_, P> {
    fn rm_clk2_enable(&mut self, gpu: u64) -> Result<RegistryValue, NvStatus> {
        if gpu != self.gpu {
            return Err(INVALID);
        }
        self.providers.rm_clk2_enable(&mut self.memory, gpu)
    }
    fn log_047868(&mut self, args: &[u64]) -> Result<(), NvStatus> {
        self.providers.log_047868(&mut self.memory, args)
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use crate::gpu::{self, KernelGpu, ProbeInfo};
    use core::ffi::c_void;
    use core::mem::MaybeUninit;
    use nv_rs_core::gpu::clock_factory::Level;
    use nv_rs_core::gpu::clock_level_memory::Region;
    use std::boxed::Box;
    use std::vec::Vec;

    unsafe extern "C" {
        fn fixture_pci_create() -> *mut c_void;
        fn fixture_pci_remove(pci: *mut c_void);
        fn fixture_pci_close(pci: *mut c_void) -> i32;
        fn fixture_mmio_enable();
        fn fixture_mmio_disable();
        fn fixture_mmio_set(offset: u64, value: u32);
        fn fixture_mmio_fail_read(offset: u64);
        fn fixture_gpu_owner_destroy(owner: *mut c_void);
        fn fixture_gpu_owner_retry(owner: *mut c_void);
        fn fixture_gpu_owner_lock(owner: *mut c_void) -> i32;
        fn fixture_gpu_owner_unlock(owner: *mut c_void);
    }

    struct GpuFixture {
        pci: *mut c_void,
        raw: *mut KernelGpu,
    }

    impl GpuFixture {
        fn new_gv100() -> Self {
            // SAFETY: Test binary runs single-threaded; allocates fresh PCI and pinned KernelGpu
            // storage with valid GV100 probe metadata and MMIO mock enabled.
            unsafe {
                fixture_mmio_enable();
                fixture_mmio_set(0, 0x1400_00a1);
                let pci = fixture_pci_create();
                assert!(!pci.is_null());
                let storage = Box::into_raw(Box::new(MaybeUninit::<KernelGpu>::uninit()));
                let info = ProbeInfo {
                    vendor: 0x10de,
                    device: 0x1db5,
                    subvendor: 0x10de,
                    subdevice: 0,
                    boot0: 0x1400_00a1,
                    boot1: 0,
                    boot42: 0x1400_0000,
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
            // SAFETY: All leases and register guards are dropped before `GpuFixture` drops;
            // retires the mock GPU, closes PCI storage, reclaims `Box`, and disables MMIO mock.
            unsafe {
                gpu::nv_rs_gpu_mark_removed(self.raw);
                fixture_pci_remove(self.pci);
                gpu::nv_rs_gpu_release_driver(self.raw);
                assert_eq!(fixture_pci_close(self.pci), 0);
                drop(Box::from_raw(self.raw.cast::<MaybeUninit<KernelGpu>>()));
                fixture_mmio_disable();
            }
        }
    }

    struct MockProviders {
        owner: NonZeroU32,
        fuse_calls: Vec<(u64, u64, u64, u32)>,
        mem_mask_calls: Vec<(u64, u64, u64)>,
        logs_68: Vec<Vec<u64>>,
        logs_69: Vec<Vec<u64>>,
        diags_45: Vec<u32>,
        diags_47: Vec<(NvStatus, u32)>,
        asserts: u32,
    }

    impl MockProviders {
        fn new(owner: u32) -> Self {
            Self {
                owner: NonZeroU32::new(owner).unwrap(),
                fuse_calls: Vec::new(),
                mem_mask_calls: Vec::new(),
                logs_68: Vec::new(),
                logs_69: Vec::new(),
                diags_45: Vec::new(),
                diags_47: Vec::new(),
                asserts: 0,
            }
        }
    }

    // SAFETY: Test-only in-memory provider; performs no hardware access, locking, or escaping
    // borrows, and obeys all `Providers` invariants within the single-threaded unit test.
    unsafe impl Providers for MockProviders {
        fn owner_key(&self) -> NonZeroU32 {
            self.owner
        }
        fn matches_gpu(&self, _gpu: &GpuLease) -> bool {
            true
        }
        fn fuse_query_118(
            &mut self,
            _memory: &mut Memory<'_, '_>,
            _registers: &mut LockedGpuRegisters,
            gpu: u64,
            fuse: ObjectOwner,
            method: u64,
            key: u32,
        ) -> Result<FusePolicy, NvStatus> {
            self.fuse_calls
                .push((gpu, fuse.identity.get(), method, key));
            Ok(FusePolicy::Value(0x5a))
        }
        fn memory_engine_mask_8c0(
            &mut self,
            _memory: &mut Memory<'_, '_>,
            _registers: &mut LockedGpuRegisters,
            gpu: u64,
            memory_system: ObjectOwner,
            method: u64,
        ) -> Result<u64, NvStatus> {
            self.mem_mask_calls
                .push((gpu, memory_system.identity.get(), method));
            Ok(0x3f)
        }
        fn rm_clk2_enable(
            &mut self,
            _memory: &mut Memory<'_, '_>,
            _gpu: u64,
        ) -> Result<RegistryValue, NvStatus> {
            Ok(RegistryValue::Value(1))
        }
        fn log_047868(
            &mut self,
            _memory: &mut Memory<'_, '_>,
            args: &[u64],
        ) -> Result<(), NvStatus> {
            self.logs_68.push(args.to_vec());
            Ok(())
        }
        fn log_047869(
            &mut self,
            _memory: &mut Memory<'_, '_>,
            args: &[u64],
        ) -> Result<(), NvStatus> {
            self.logs_69.push(args.to_vec());
            Ok(())
        }
        fn diagnostic_046745(
            &mut self,
            _memory: &mut Memory<'_, '_>,
            site: u32,
        ) -> Result<(), NvStatus> {
            self.diags_45.push(site);
            Ok(())
        }
        fn diagnostic_046747(
            &mut self,
            _memory: &mut Memory<'_, '_>,
            status: NvStatus,
            site: u32,
        ) -> Result<(), NvStatus> {
            self.diags_47.push((status, site));
            Ok(())
        }
        fn clock_assert_020158(&mut self, _memory: &mut Memory<'_, '_>) -> Result<(), NvStatus> {
            self.asserts += 1;
            Ok(())
        }
    }

    #[test]
    fn partition_cache_policy_and_register_io_enforce_guards() {
        let fixture = GpuFixture::new_gv100();
        let lease = fixture.lease();
        // SAFETY: Test owns `lease` exclusively in sleepable context without recursive locking.
        let mut registers = unsafe { lease.lock_register_io().unwrap() };

        let owner = NonZeroU32::new(7).unwrap();
        let other_owner = NonZeroU32::new(9).unwrap();
        let gpu_addr = 0x10_0000u64;
        let fuse_addr = 0x20_0000u64;
        let bus_addr = 0x30_0000u64;
        let mem_addr = 0x40_0000u64;

        let mut gpu_buf = std::vec![0u8; 0x2000];
        let mut fuse_buf = std::vec![0u8; 0x200];
        let mut bus_buf = std::vec![0u8; 0x700];
        let mut mem_buf = std::vec![0u8; 0x4400];
        nv_rs_core::le::idx::put_u64(&mut gpu_buf, 0x1e78, fuse_addr);
        nv_rs_core::le::idx::put_u64(&mut gpu_buf, 0x1f78, bus_addr);
        nv_rs_core::le::idx::put_u64(&mut gpu_buf, 0x1ec0, mem_addr);
        nv_rs_core::le::idx::put_u32(&mut bus_buf, 0x664, 12);

        let mut regions = [
            Region {
                owner,
                address: NonZeroU64::new(gpu_addr).unwrap(),
                role: Role::Gpu,
                writable: true,
                bytes: &mut gpu_buf,
            },
            Region {
                owner,
                address: NonZeroU64::new(fuse_addr).unwrap(),
                role: Role::Other,
                writable: true,
                bytes: &mut fuse_buf,
            },
            Region {
                owner,
                address: NonZeroU64::new(bus_addr).unwrap(),
                role: Role::Other,
                writable: false,
                bytes: &mut bus_buf,
            },
            Region {
                owner,
                address: NonZeroU64::new(mem_addr).unwrap(),
                role: Role::MemorySystem,
                writable: true,
                bytes: &mut mem_buf,
            },
        ];
        let memory = Memory::bind(owner, &mut regions).unwrap();
        let mut providers = MockProviders::new(7);
        let mut transport = Transport {
            memory,
            providers: &mut providers,
            registers: &mut registers,
            gpu: gpu_addr,
            errno: None,
        };

        assert_eq!(transport.gpu_owner(), owner);

        // Foreign owner rejected on fuse_query_118 and bus_count_664.
        let foreign_fuse = ObjectOwner {
            gpu: other_owner,
            identity: NonZeroU64::new(fuse_addr).unwrap(),
        };
        assert_eq!(transport.fuse_query_118(foreign_fuse, 3), Err(INVALID));
        let foreign_bus = ObjectOwner {
            gpu: other_owner,
            identity: NonZeroU64::new(bus_addr).unwrap(),
        };
        assert_eq!(transport.bus_count_664(foreign_bus), Err(INVALID));

        // Zero fuse method -> NOT_SUPPORTED; non-zero delegates to providers.
        let fuse_owner = ObjectOwner {
            gpu: owner,
            identity: NonZeroU64::new(fuse_addr).unwrap(),
        };
        assert_eq!(
            transport.fuse_query_118(fuse_owner, 3),
            Err(NvStatus::NOT_SUPPORTED)
        );
        transport.store(fuse_addr + 0x118, 64, 0xdead_beef).unwrap();
        assert_eq!(
            transport.fuse_query_118(fuse_owner, 3),
            Ok(FusePolicy::Value(0x5a))
        );
        let bus_owner = ObjectOwner {
            gpu: owner,
            identity: NonZeroU64::new(bus_addr).unwrap(),
        };
        assert_eq!(transport.bus_count_664(bus_owner), Ok(12));

        // Partition owners capture and zero-link rejection.
        let captured = transport.capture_partition_owners().unwrap();
        assert_eq!(
            captured,
            PartitionOwners::bind(owner, fuse_owner, bus_owner).unwrap()
        );
        transport.store(gpu_addr + 0x1e78, 64, 0).unwrap();
        assert_eq!(transport.capture_partition_owners().err(), Some(INVALID));

        // MemorySystem engine mask: zero method -> NOT_SUPPORTED, non-zero -> delegates.
        assert_eq!(
            transport.memory_engine_mask_8c0(),
            Err(NvStatus::NOT_SUPPORTED)
        );
        transport.store(mem_addr + 0x8c0, 64, 0x1122_3344).unwrap();
        assert_eq!(transport.memory_engine_mask_8c0(), Ok(0x3f));

        // Diagnostics record exact codes and sites.
        transport.query_failure_diagnostic(NvStatus(0x2a)).unwrap();
        transport.zero_count_diagnostic().unwrap();
        transport
            .cache_query_failure_diagnostic(NvStatus(0x33))
            .unwrap();
        transport.log_047868(&[1, 2]).unwrap();
        transport.diagnostic_046745(0x99).unwrap();
        transport.clock_assert_020158().unwrap();

        // Policy rejects foreign GPU identity and delegates matching GPU.
        assert_eq!(transport.rm_clk2_enable(gpu_addr + 8), Err(INVALID));
        assert_eq!(
            transport.rm_clk2_enable(gpu_addr),
            Ok(RegistryValue::Value(1))
        );

        // RegisterIo: only strap offset 0x101000 is readable; writes are unsupported.
        assert_eq!(transport.write32(0x101000, 1), Err(NvStatus::NOT_SUPPORTED));
        assert_eq!(transport.read32(0x101004), Err(NvStatus::NOT_SUPPORTED));
        assert_eq!(transport.errno, None);

        // SAFETY: Updates single-threaded MMIO mock register table for strap offset 0x101000.
        unsafe { fixture_mmio_set(0x101000, 0x0012_3456) };
        assert_eq!(transport.read32(0x101000), Ok(0x0012_3456));
        assert_eq!(transport.errno, None);

        // SAFETY: Arms single-threaded MMIO mock read failure on 0x101000.
        unsafe { fixture_mmio_fail_read(0x101000) };
        assert_eq!(transport.read32(0x101000), Err(NvStatus::NOT_SUPPORTED));
        assert_eq!(transport.errno, Some(-5));

        assert_eq!(
            providers.fuse_calls,
            std::vec![(gpu_addr, fuse_addr, 0xdead_beef, 3)]
        );
        assert_eq!(
            providers.mem_mask_calls,
            std::vec![(gpu_addr, mem_addr, 0x1122_3344)]
        );
        assert_eq!(providers.logs_68, std::vec![std::vec![1, 2]]);
        assert_eq!(
            providers.logs_69,
            std::vec![
                std::vec![0xe461ce3, 0x3e1000, 0x2a],
                std::vec![0xe461ce3, 0x450000],
                std::vec![0xe02019b, 0x2780000],
            ]
        );
        assert_eq!(providers.diags_45, std::vec![0x45, 0x278, 0x99]);
        assert_eq!(providers.diags_47, std::vec![(NvStatus(0x2a), 0x3e)]);
        assert_eq!(providers.asserts, 1);
    }

    #[test]
    fn validate_images_and_table_lookup_cover_fallback_overflow_and_mismatches() {
        let fixture = GpuFixture::new_gv100();
        let lease = fixture.lease();
        // SAFETY: Test owns `lease` exclusively in sleepable context without recursive locking.
        let mut registers = unsafe { lease.lock_register_io().unwrap() };

        let owner = NonZeroU32::new(5).unwrap();
        let gpu_addr = 0x100_0000u64;
        let clk_addr = 0x200_0000u64;
        let cache_addr = 0x300_0000u64;
        let level_addr = 0x400_0000u64;
        let parent_addr = 0x500_0000u64;
        let mem_addr = 0x600_0000u64;
        let tbl0_addr = 0x700_0000u64;
        let tbl2_addr = 0x710_0000u64;

        let mut gpu_buf = std::vec![0u8; 0x2000];
        let mut clk_buf = std::vec![0u8; 0x1400];
        let mut cache_buf = std::vec![0u8; 0x2a500];
        let mut level_buf = std::vec![0u8; 0x5400];
        let mut parent_buf = std::vec![0u8; 0x5400];
        let mut mem_buf = std::vec![0u8; 0x4400];
        let mut tbl0_buf = std::vec![0u8; 0x20];
        let mut tbl2_buf = std::vec![0u8; 0x20];

        nv_rs_core::le::idx::put_u64(&mut gpu_buf, 0x1ec0, mem_addr);
        nv_rs_core::le::idx::put_u64(&mut clk_buf, 0x810, tbl0_addr);
        nv_rs_core::le::idx::put_u64(&mut clk_buf, 0x820, tbl2_addr);

        let mut regions = [
            Region {
                owner,
                address: NonZeroU64::new(gpu_addr).unwrap(),
                role: Role::Gpu,
                writable: false,
                bytes: &mut gpu_buf,
            },
            Region {
                owner,
                address: NonZeroU64::new(clk_addr).unwrap(),
                role: Role::ClockManager,
                writable: true,
                bytes: &mut clk_buf,
            },
            Region {
                owner,
                address: NonZeroU64::new(cache_addr).unwrap(),
                role: Role::Pool,
                writable: true,
                bytes: &mut cache_buf,
            },
            Region {
                owner,
                address: NonZeroU64::new(level_addr).unwrap(),
                role: Role::Pool,
                writable: true,
                bytes: &mut level_buf,
            },
            Region {
                owner,
                address: NonZeroU64::new(parent_addr).unwrap(),
                role: Role::Pool,
                writable: false,
                bytes: &mut parent_buf,
            },
            Region {
                owner,
                address: NonZeroU64::new(mem_addr).unwrap(),
                role: Role::MemorySystem,
                writable: false,
                bytes: &mut mem_buf,
            },
            Region {
                owner,
                address: NonZeroU64::new(tbl0_addr).unwrap(),
                role: Role::Table,
                writable: false,
                bytes: &mut tbl0_buf,
            },
            Region {
                owner,
                address: NonZeroU64::new(tbl2_addr).unwrap(),
                role: Role::Table,
                writable: false,
                bytes: &mut tbl2_buf,
            },
        ];
        let memory = Memory::bind(owner, &mut regions).unwrap();
        let mut providers = MockProviders::new(5);
        let mut transport = Transport {
            memory,
            providers: &mut providers,
            registers: &mut registers,
            gpu: gpu_addr,
            errno: None,
        };

        let images = Images {
            gpu: gpu_addr,
            clock: clk_addr,
            level: level_addr,
            parent: Some(parent_addr),
            cache: cache_addr,
        };
        let level = Level {
            index: 0,
            offset: 0,
            predecessor: None,
        };

        // Valid full image set passes.
        assert_eq!(transport.validate_images(images, level), Ok(()));
        // Mismatched GPU address fails with INVALID.
        let bad_gpu = Images {
            gpu: gpu_addr + 0x10,
            ..images
        };
        assert_eq!(transport.validate_images(bad_gpu, level), Err(INVALID));
        // Mismatched provider owner_key fails with INVALID.
        transport.providers.owner = NonZeroU32::new(6).unwrap();
        assert_eq!(transport.validate_images(images, level), Err(INVALID));
        transport.providers.owner = owner;

        // Direct table hit at index 2.
        assert_eq!(
            transport.table_lookup_020418(clk_addr, 2),
            Ok(Some(tbl2_addr))
        );
        // Zero slot at index 1 falls back to slot 0 (clock + 0x810).
        assert_eq!(
            transport.table_lookup_020418(clk_addr, 1),
            Ok(Some(tbl0_addr))
        );
        // Zero slot AND zero fallback logs diagnostic and returns Ok(None).
        transport.store(clk_addr + 0x810, 64, 0).unwrap();
        assert_eq!(transport.table_lookup_020418(clk_addr, 1), Ok(None));
        assert_eq!(
            transport.providers.logs_69,
            std::vec![std::vec![0xe22393e, 0x41b1000, 1]]
        );
    }
}
