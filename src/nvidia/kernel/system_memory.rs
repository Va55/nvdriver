//! One RM SystemMemory resource backed by the real Linux DMA adapter.
//! GPU readiness is queried through an owned lifetime guard, never a stored
//! shared reference into storage that C close/remove may mutate or free.
use crate::dma::LinuxDma;
use core::{ffi::c_void, mem::ManuallyDrop};
use nv_rs_abi::{NvStatus, RmAlloc};
use nv_rs_core::{
    dma::{self, Constraints, Manager, Pin, PinKind},
    system_memory::{Descriptor, Params, Policy, SystemMemory},
};

/// An owning GPU-state lease, acquired atomically against GPU close/removal.
/// Implementations may not use a borrowed &KernelGpu surviving C mutable FFI.
/// close() must retain its lease on failure and never report a prepared GPU as
/// hardware-ready. A raw pointer alone cannot implement this ownership contract.
pub trait GpuLifetime {
    fn hardware_ready(&self) -> bool;
    fn close(&mut self) -> Result<(), NvStatus>;
}

pub struct KernelSystemMemory<G: GpuLifetime> {
    pool: Option<SystemMemory<LinuxDma, 1>>,
    pending_backend: Option<LinuxDma>,
    // Accidental owner drop must retain GPU storage rather than release its
    // lifetime lease while leaked DMA backing can still reference the device.
    gpu: ManuallyDrop<G>,
    root: u32,
    parent: u32,
    object: u32,
    policy: Policy,
    dma_closed: bool,
    closed: bool,
}
pub struct PrepareFailure<G: GpuLifetime> {
    pub error: i32,
    /// Contains the GPU lease and any acquired DMA context; call close/retry.
    pub owner: KernelSystemMemory<G>,
}
fn dma_status(error: dma::Error) -> NvStatus {
    match error {
        dma::Error::Busy => NvStatus::STATE_IN_USE,
        dma::Error::InvalidConstraints | dma::Error::InvalidRequest => NvStatus::INVALID_ARGUMENT,
        _ => NvStatus(0x40),
    }
}
impl<G: GpuLifetime> KernelSystemMemory<G> {
    /// # Safety
    /// gpu is a real owning state lease and pci is the same live driver-owned
    /// device. The caller holds the GPU/RM lifetime lock across this call and
    /// all owner operations. Namespace and policy facts come from validated RM
    /// objects, authenticated caller state and actual HAL/DMA capabilities.
    /// No pointer or policy field comes directly from user memory.
    pub unsafe fn prepare(
        pci: *mut c_void,
        gpu: G,
        root: u32,
        parent: u32,
        object: u32,
        mut policy: Policy,
        constraints: Constraints,
    ) -> Result<Self, PrepareFailure<G>> {
        // SAFETY: Caller upholds the `# Safety` contract above (`pci` is a live owned PCI token
        // retained across `LinuxDma::from_owned_pci`), and null/zero arguments are rejected below.
        unsafe {
            // Never accept a caller's assertion that hardware is ready.
            policy.ready = false;
            let mut owner = Self {
                pool: None,
                pending_backend: None,
                gpu: ManuallyDrop::new(gpu),
                root,
                parent,
                object,
                policy,
                dma_closed: false,
                closed: false,
            };
            if pci.is_null()
                || root == 0
                || parent == 0
                || object == 0
                || object == root
                || object == parent
            {
                return Err(PrepareFailure { error: -22, owner });
            }
            if constraints.validate().is_err() {
                return Err(PrepareFailure { error: -22, owner });
            }
            let backend = match LinuxDma::from_owned_pci(pci, u32::from(constraints.dma_bits)) {
                Ok(backend) => backend,
                Err(error) => {
                    return Err(PrepareFailure {
                        error: error.0,
                        owner,
                    })
                }
            };
            match Manager::new_retaining(backend, constraints) {
                Ok(manager) => owner.pool = Some(SystemMemory::new(manager)),
                Err((_, backend)) => {
                    owner.pending_backend = Some(backend);
                    return Err(PrepareFailure { error: -12, owner });
                }
            }
            Ok(owner)
        }
    }
    fn validate(&self, root: u32, parent: u32, object: u32) -> Result<(), NvStatus> {
        if self.closed || self.dma_closed {
            return Err(NvStatus(0x40));
        }
        if root != self.root {
            return Err(NvStatus(0x23));
        }
        if parent != self.parent {
            return Err(NvStatus(0x36));
        }
        if object != self.object {
            return Err(NvStatus(0x34));
        }
        Ok(())
    }
    /// Request and nested parameters are copied kernel buffers. The enclosing
    /// RM layer resolves/generated IDs and authenticates the namespace first.
    pub fn allocate(&mut self, request: &mut RmAlloc, bytes: &mut [u8]) -> NvStatus {
        let result = (|| {
            self.validate(request.h_root, request.h_parent, request.h_new)?;
            if request.class != 0x3e {
                return Err(NvStatus::INVALID_CLASS);
            }
            if request.flags != 0 || request.rights != 0 {
                return Err(NvStatus::NOT_SUPPORTED);
            }
            if request.params_size != 128 || bytes.len() != 128 {
                return Err(NvStatus::INVALID_ARGUMENT);
            }
            if request.params == 0 {
                return Err(NvStatus::INVALID_ARGUMENT);
            }
            let mut policy = self.policy;
            policy.ready = self.gpu.hardware_ready();
            if !policy.ready {
                return Err(NvStatus(0x40));
            }
            let mut params = Params([0; 128]);
            nv_rs_core::le::idx::copy(&mut params.0, bytes);
            let pool = self.pool.as_mut().ok_or(NvStatus(0x40))?;
            let result = pool.allocate(self.root, self.parent, self.object, &mut params, policy);
            nv_rs_core::le::idx::copy(bytes, &params.0);
            // Retained failed DMA handles remain in the owned pool. close()
            // drains them even if allocation failed before descriptor publish.
            result.map(|_| ()).map_err(|failure| failure.status)
        })();
        let status = result.err().unwrap_or(NvStatus::OK);
        request.status = status.0;
        status
    }
    pub fn descriptor(&self) -> Option<Descriptor> {
        if self.closed || !self.gpu.hardware_ready() {
            return None;
        }
        self.pool.as_ref()?.descriptor(self.root, self.object)
    }
    pub fn pin(&mut self, kind: PinKind) -> Result<Pin, NvStatus> {
        self.validate(self.root, self.parent, self.object)?;
        if !self.gpu.hardware_ready() {
            return Err(NvStatus(0x40));
        }
        self.pool
            .as_mut()
            .ok_or(NvStatus(0x40))?
            .pin(self.root, self.object, kind)
    }
    /// # Safety
    /// The actual GPU mapping/work represented by pin has been withdrawn and
    /// completed. CPU/DMA barriers alone are not proof of GPU quiescence.
    pub unsafe fn unpin_after_gpu_quiescence(&mut self, pin: Pin) -> Result<(), dma::PinFailure> {
        match self.pool.as_mut() {
            Some(pool) => pool.unpin(pin),
            None => Err(dma::PinFailure {
                error: dma::Error::Stale,
                pin,
            }),
        }
    }
    pub fn sync_for_device(&mut self, offset: u64, bytes: u64) -> Result<(), NvStatus> {
        if self.closed || !self.gpu.hardware_ready() {
            return Err(NvStatus(0x40));
        }
        self.pool.as_mut().ok_or(NvStatus(0x40))?.sync_for_device(
            self.root,
            self.object,
            offset,
            bytes,
        )
    }
    pub fn sync_for_cpu(&mut self, offset: u64, bytes: u64) -> Result<(), NvStatus> {
        if self.closed || !self.gpu.hardware_ready() {
            return Err(NvStatus(0x40));
        }
        self.pool.as_mut().ok_or(NvStatus(0x40))?.sync_for_cpu(
            self.root,
            self.object,
            offset,
            bytes,
        )
    }
    pub fn close(&mut self) -> Result<(), NvStatus> {
        if self.closed {
            return Err(NvStatus(0x40));
        }
        if !self.dma_closed {
            if let Some(pool) = self.pool.as_mut() {
                pool.close()?;
                pool.backend_mut_if_empty()
                    .map_err(dma_status)?
                    .close_in_place()
                    .map_err(|_| NvStatus(0x40))?;
            }
            if let Some(backend) = self.pending_backend.as_mut() {
                backend.close_in_place().map_err(|_| NvStatus(0x40))?;
            }
            self.pool = None;
            self.pending_backend = None;
            self.dma_closed = true;
        }
        self.gpu.close()?;
        self.closed = true;
        // SAFETY: All DMA resources and `self.gpu.close()` succeeded above, and `self.closed` is
        // set to `true` so `self.gpu` will never be accessed or dropped again.
        unsafe {
            ManuallyDrop::drop(&mut self.gpu);
        }
        Ok(())
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use std::{cell::Cell, rc::Rc};

    unsafe extern "C" {
        fn fixture_pci_create() -> *mut c_void;
        fn fixture_pci_close(pci: *mut c_void) -> i32;
        fn fixture_live_dma() -> u32;
        fn fixture_fail_context_closes(count: u32);
    }

    struct FixtureReset;
    impl Drop for FixtureReset {
        fn drop(&mut self) {
            // SAFETY: Resets single-threaded mock DMA close failure counter after each test.
            unsafe { fixture_fail_context_closes(0) };
        }
    }

    struct MockGpu {
        ready: Rc<Cell<bool>>,
        fail_close: Rc<Cell<bool>>,
        close_calls: Rc<Cell<u32>>,
        drops: Rc<Cell<u32>>,
    }

    impl MockGpu {
        fn new(ready: bool) -> (Self, Rc<Cell<bool>>, Rc<Cell<bool>>, Rc<Cell<u32>>, Rc<Cell<u32>>) {
            let r = Rc::new(Cell::new(ready));
            let f = Rc::new(Cell::new(false));
            let c = Rc::new(Cell::new(0));
            let d = Rc::new(Cell::new(0));
            (
                Self {
                    ready: r.clone(),
                    fail_close: f.clone(),
                    close_calls: c.clone(),
                    drops: d.clone(),
                },
                r,
                f,
                c,
                d,
            )
        }
    }

    impl GpuLifetime for MockGpu {
        fn hardware_ready(&self) -> bool {
            self.ready.get()
        }
        fn close(&mut self) -> Result<(), NvStatus> {
            self.close_calls.set(self.close_calls.get() + 1);
            if self.fail_close.get() {
                Err(NvStatus::STATE_IN_USE)
            } else {
                Ok(())
            }
        }
    }

    impl Drop for MockGpu {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }

    fn test_constraints() -> Constraints {
        Constraints {
            dma_bits: 40,
            max_segment_bytes: 1 << 30,
            segment_boundary_mask: u64::MAX,
        }
    }

    fn test_policy() -> Policy {
        Policy {
            ready: true, // prepare() must unconditionally clear caller's ready flag
            privilege: 0,
            vgx_hypervisor: false,
            os_page_size: 4096,
            gpu_page_size: 4096,
            virtualized_or_fwclient: false,
            confidential_computing: false,
            cpu_cache_mode: 1,
            physical_contiguous: false,
        }
    }

    fn valid_params_bytes() -> [u8; 128] {
        let mut bytes = [0u8; 128];
        nv_rs_core::le::idx::put_u32(&mut bytes, 0, 1);
        nv_rs_core::le::idx::put_u32(&mut bytes, 24, 0x2200_0000);
        nv_rs_core::le::idx::put_u64(&mut bytes, 64, 4097);
        bytes
    }

    fn valid_alloc(root: u32, parent: u32, object: u32) -> RmAlloc {
        RmAlloc {
            h_root: root,
            h_parent: parent,
            h_new: object,
            class: 0x3e,
            flags: 0,
            params: 0x1000,
            params_size: 128,
            rights: 0,
            status: 0,
        }
    }

    #[test]
    fn prepare_validates_arguments_and_retains_gpu_lease_on_error() {
        let _reset = FixtureReset;
        // SAFETY: `fixture_pci_create` allocates a valid host-mock PCI lease for this test.
        let pci = unsafe { fixture_pci_create() };
        assert!(!pci.is_null());

        let bad_cases = [
            (core::ptr::null_mut(), 1, 2, 3, test_constraints()),
            (pci, 0, 2, 3, test_constraints()),
            (pci, 1, 0, 3, test_constraints()),
            (pci, 1, 2, 0, test_constraints()),
            (pci, 1, 2, 1, test_constraints()),
            (pci, 1, 2, 2, test_constraints()),
            (
                pci,
                1,
                2,
                3,
                Constraints {
                    dma_bits: 0,
                    ..test_constraints()
                },
            ),
        ];

        for (p, root, parent, obj, constraints) in bad_cases {
            let (gpu, _, _, close_calls, drops) = MockGpu::new(true);
            // SAFETY: Testing pre-DMA validation failures on a mock PCI lease.
            let res = unsafe {
                KernelSystemMemory::prepare(p, gpu, root, parent, obj, test_policy(), constraints)
            };
            let mut owner = match res {
                Err(fail) => {
                    assert_eq!(fail.error, -22);
                    fail.owner
                }
                Ok(_) => panic!("invalid prepare inputs must fail"),
            };
            assert_eq!(drops.get(), 0);
            assert_eq!(close_calls.get(), 0);
            assert_eq!(owner.close(), Ok(()));
            assert_eq!(close_calls.get(), 1);
            assert_eq!(drops.get(), 1);
        }

        assert_eq!(
            // SAFETY: `fixture_live_dma` reads a plain test counter.
            unsafe { fixture_live_dma() },
            0
        );
        // SAFETY: `pci` was allocated by `fixture_pci_create` and has no live DMA contexts.
        assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
    }

    #[test]
    fn allocate_pin_sync_and_close_retry_lifecycle() {
        let _reset = FixtureReset;
        // SAFETY: `fixture_pci_create` allocates a valid host-mock PCI lease for this test.
        let pci = unsafe { fixture_pci_create() };
        assert!(!pci.is_null());

        let (gpu, ready, fail_close, close_calls, drops) = MockGpu::new(false);
        // SAFETY: `pci` is a live mock PCI lease with 40-bit DMA mask.
        let mut mem = unsafe {
            KernelSystemMemory::prepare(pci, gpu, 10, 20, 30, test_policy(), test_constraints())
        }
        .ok()
        .expect("prepare");

        // Validation error ordering on allocate().
        let mut buf = valid_params_bytes();
        let mut req = valid_alloc(99, 20, 30);
        assert_eq!(mem.allocate(&mut req, &mut buf), NvStatus(0x23));
        assert_eq!(req.status, 0x23);

        req = valid_alloc(10, 99, 30);
        assert_eq!(mem.allocate(&mut req, &mut buf), NvStatus(0x36));
        req = valid_alloc(10, 20, 99);
        assert_eq!(mem.allocate(&mut req, &mut buf), NvStatus(0x34));

        req = valid_alloc(10, 20, 30);
        req.class = 0x41;
        assert_eq!(mem.allocate(&mut req, &mut buf), NvStatus::INVALID_CLASS);

        req = valid_alloc(10, 20, 30);
        req.flags = 1;
        assert_eq!(mem.allocate(&mut req, &mut buf), NvStatus::NOT_SUPPORTED);

        req = valid_alloc(10, 20, 30);
        req.rights = 1;
        assert_eq!(mem.allocate(&mut req, &mut buf), NvStatus::NOT_SUPPORTED);

        req = valid_alloc(10, 20, 30);
        req.params_size = 64;
        assert_eq!(mem.allocate(&mut req, &mut buf), NvStatus::INVALID_ARGUMENT);

        req = valid_alloc(10, 20, 30);
        assert_eq!(
            mem.allocate(&mut req, &mut buf[..64]),
            NvStatus::INVALID_ARGUMENT
        );

        req = valid_alloc(10, 20, 30);
        req.params = 0;
        assert_eq!(mem.allocate(&mut req, &mut buf), NvStatus::INVALID_ARGUMENT);

        // Even though test_policy() passed ready=true, prepare() cleared it and gpu.hardware_ready() is false.
        req = valid_alloc(10, 20, 30);
        assert_eq!(mem.allocate(&mut req, &mut buf), NvStatus(0x40));
        assert!(mem.descriptor().is_none());

        // Enable GPU readiness and perform a real mock DMA allocation.
        ready.set(true);
        req = valid_alloc(10, 20, 30);
        assert_eq!(mem.allocate(&mut req, &mut buf), NvStatus::OK);
        assert_eq!(req.status, 0);

        let desc = mem.descriptor().expect("allocated descriptor");
        assert_eq!(desc.root, 10);
        assert_eq!(desc.parent, 20);
        assert_eq!(desc.object, 30);
        assert_eq!(desc.size, 8192);
        assert_ne!(desc.device_address, 0);

        // Pin blocks close until quiescence unpin; sync calls succeed while ready.
        let pin = mem.pin(PinKind::InFlight).expect("pin");
        assert_eq!(mem.sync_for_device(0, 4096), Ok(()));
        assert_eq!(mem.sync_for_cpu(0, 4096), Ok(()));
        assert_eq!(mem.close(), Err(NvStatus::STATE_IN_USE));
        assert_eq!(close_calls.get(), 0);
        assert_eq!(drops.get(), 0);

        // Temporarily unready GPU hides descriptor and rejects pin/sync.
        ready.set(false);
        assert!(mem.descriptor().is_none());
        assert_eq!(mem.pin(PinKind::InFlight).err(), Some(NvStatus(0x40)));
        assert_eq!(mem.sync_for_device(0, 4096), Err(NvStatus(0x40)));
        assert_eq!(mem.sync_for_cpu(0, 4096), Err(NvStatus(0x40)));
        ready.set(true);

        // SAFETY: No hardware GPU references exist in this host mock unit test.
        assert!(unsafe { mem.unpin_after_gpu_quiescence(pin) }.is_ok());

        // 1) Transient DMA context close failure retains GPU lease and blocks drop.
        // SAFETY: Configures single-threaded mock DMA close failure counter.
        unsafe { fixture_fail_context_closes(1) };
        assert_eq!(mem.close(), Err(NvStatus(0x40)));
        assert_eq!(close_calls.get(), 0);
        assert_eq!(drops.get(), 0);

        // 2) DMA closes on retry, then gpu.close() fails transiently without dropping gpu.
        fail_close.set(true);
        assert_eq!(mem.close(), Err(NvStatus::STATE_IN_USE));
        assert_eq!(close_calls.get(), 1);
        assert_eq!(drops.get(), 0);
        assert_eq!(
            // SAFETY: `fixture_live_dma` reads a plain test counter.
            unsafe { fixture_live_dma() },
            0
        );

        // 3) Final close succeeds, drops gpu once, and rejects a subsequent close.
        fail_close.set(false);
        assert_eq!(mem.close(), Ok(()));
        assert_eq!(close_calls.get(), 2);
        assert_eq!(drops.get(), 1);
        assert_eq!(mem.close(), Err(NvStatus(0x40)));
        assert!(mem.descriptor().is_none());

        // SAFETY: `pci` was allocated by `fixture_pci_create` and all DMA contexts are closed.
        assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
    }
}

