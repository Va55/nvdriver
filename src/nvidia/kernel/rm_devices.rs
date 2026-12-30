//! Per-file0080/2080 references to a genuinely initialized GPU owner.
//! This is deliberately not constructed by PCI probe/PfSoftware: the attach
//! registry implementation must supply the completed StatePreInit/Init/Load
//! capability. No caller-ready flag or entire-constructor callback is accepted.
use crate::{
    gpu::GpuLease,
    rm_device_controls::{self, ClassState, HostState},
};
use nv_rs_abi::{NvStatus, RmAlloc, RmControl};
use nv_rs_core::{
    device_resources::{DeviceParams, DEVICE, SUBDEVICE},
    device_share::{ClientSecurityServices, SavedShare, ShareFacts},
    gpu::RuntimeVariant,
    resources::ResourceDescriptor,
    rm::{Object, ResourceBackend},
};
const INVALID_STATE: NvStatus = NvStatus(0x40);
/// Current facts read from the retained initialized runtime under its lock.
#[derive(Clone, Copy)]
pub struct Snapshot {
    pub device_instance: u32,
    pub gpu_mask: u32,
    pub physical_index: u32,
    pub subdevice_instance: u32,
    pub runtime: RuntimeVariant,
    pub firmware_client: bool,
    pub pending_recovery_96d: bool,
    pub limit_fullchip_reset: bool,
    pub fullchip_reset_917: bool,
    pub share: ShareFacts,
}
/// # Safety
/// Implement only for an actual successful initialized-owner lease supplied by
/// attach registration. It owns the complete engine/runtime graph and GPU/module
/// lifetime; PCI prepared or CPU PfSoftware construction is insufficient.
/// Methods read/execute real serialized runtime/OS policy. No success defaults.
pub unsafe trait InitializedGroup {
    type Subdevice: SubdeviceRegistration;
    type Access: GroupAccess<Subdevice = Self::Subdevice>;
    fn lease(&self) -> &GpuLease;
    /// Retain this exact generation/runtime/group identity for child VA/channel
    /// ownership. Never resolve the current registry slot by instance again.
    fn try_clone(&self) -> Result<Self, NvStatus>
    where
        Self: Sized;
    /// Owned, same-GPU operation guard and transitive runtime lease. It must
    /// not borrow this movable Group value; retain all runtime storage itself.
    fn access(&self) -> Result<Self::Access, NvStatus>;
}
/// Owns the real operation mutex and complete runtime lifetime through the
/// whole constructor transaction. Methods must not reacquire that mutex.
pub trait GroupAccess {
    type Subdevice: SubdeviceRegistration;
    fn snapshot(&mut self) -> Result<Snapshot, NvStatus>;
    fn api_lock_owned(&self) -> bool;
    fn host_state(&mut self) -> Result<HostState, NvStatus>;
    /// Own the real registered class rows and initialized suppression cache
    /// through this borrow. Read/initialize SuppressClassList from its actual
    /// registry owner first; missing service is Err, never default-empty.
    fn class_state(&mut self) -> Result<ClassState<'_>, NvStatus>;

    fn accessible(&mut self) -> Result<bool, NvStatus>;
    fn allocation_allowed(&mut self, class_bit: u32) -> Result<bool, NvStatus>;
    /// Allocate stable state and append actual per-GPU registration under this
    /// guard, rechecking removal before commit. Err publishes no registration.
    fn register_subdevice(&mut self, state: SubdeviceState) -> Result<Self::Subdevice, NvStatus>;
}
/// Stable software notification state initialized by actual057381. The registry
/// allocates/owns its stable storage before appending the GPU's subdevice list.
/// Registration callbacks must never borrow the movable per-file backend.
pub struct SubdeviceState {
    pub root: u32,
    pub handle: u32,
    pub device_handle: u32,
    pub device_instance: u32,
    pub subdevice_instance: u32,
    pub notification_actions: [u32; 198],
    pub notifier_memory_handle: u32,
    pub semaphore_memory_handle: u32,
    pub flag_6b2: bool,
}
/// Close removes the actual per-GPU registration and all associated notification
/// state. Err retains complete storage/callback ownership for retry.
pub trait SubdeviceRegistration {
    fn close(&mut self) -> Result<(), NvStatus>;
}
/// Required real attach/global-resource owner. Deviceinstance is a gpumgr
/// device-group index, never the prepared-registry slot/BDF/GPU_ID. Implement
/// acquisition using the real registered group and generational initialized
/// capability. Methods below are narrow ownership/OS operations, not an opaque
/// Device constructor or synthetic completion service.
pub trait RegistryOwner: ClientSecurityServices {
    type Group: InitializedGroup<Subdevice = Self::Subdevice>;
    type Subdevice: SubdeviceRegistration;
    fn acquire_device(&mut self, instance: u32) -> Result<Self::Group, NvStatus>;
    /// Original globally valid subdevice IDs0..7. One-member group resolves its
    /// sole GPU for any valid ID; multi-member resolution needs exact mapping.
    fn acquire_subdevice(
        &mut self,
        parent: &Self::Group,
        instance: u32,
    ) -> Result<Self::Group, NvStatus>;
    fn caller_privilege(&mut self) -> Result<u32, NvStatus>;
    fn release_vaspace(&mut self, token: u64) -> Result<(), NvStatus>;
}
enum Data<S> {
    Device { share: SavedShare },
    Subdevice { registration: S },
}
struct Entry<G, S> {
    object: Object,
    instance: u32,
    group: G,
    data: Data<S>,
}
/// Resource ownership is published in this table only after all construction
/// work succeeds. File teardown must retain this owner on any close failure.
pub struct Devices<R: RegistryOwner, const N: usize> {
    registry: R,
    entries: [Option<Entry<R::Group, R::Subdevice>>; N],
    next_cookie: u64,
}
impl<R: RegistryOwner, const N: usize> Devices<R, N> {
    pub const fn new(registry: R) -> Self {
        Self {
            registry,
            entries: [const { None }; N],
            next_cookie: 1,
        }
    }
    pub fn live_count(&self) -> usize {
        self.entries.iter().flatten().count()
    }
    fn slot(&self, object: Object) -> Option<usize> {
        self.entries
            .iter()
            .position(|x| x.as_ref().is_some_and(|e| e.object == object))
    }
    /// Inherit the actual parent owner for VA/channel construction. The owned
    /// capability must outlive pending DMA/reset/removal cleanup of that child.
    pub fn group_for_object(&self, object: Object) -> Result<R::Group, NvStatus> {
        self.entries[self.slot(object).ok_or(INVALID_STATE)?]
            .as_ref()
            .ok_or(INVALID_STATE)?
            .group
            .try_clone()
    }
    pub fn saved_share(&self, object: Object) -> Option<SavedShare> {
        match &self.entries[self.slot(object)?].as_ref()?.data {
            Data::Device { share } => Some(*share),
            _ => None,
        }
    }
    fn supported(snapshot: Snapshot) -> Result<(), NvStatus> {
        // Concrete ordinary V100/native path. Other real runtimes/groups need
        // their required RPC/SLI algorithms; none are silently skipped.
        if snapshot.runtime != RuntimeVariant::PfMonolithic
            || snapshot.firmware_client
            || snapshot.share.virtualized
            || snapshot.gpu_mask.count_ones() != 1
        {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        if snapshot.physical_index >= 32
            || snapshot.gpu_mask != (1u32 << snapshot.physical_index)
            || snapshot.share.gpu_mask != snapshot.gpu_mask
        {
            return Err(INVALID_STATE);
        }
        Ok(())
    }
}
impl<R: RegistryOwner, const N: usize> ResourceBackend for Devices<R, N> {
    fn create(
        &mut self,
        descriptor: &'static ResourceDescriptor,
        parent: Object,
        request: &RmAlloc,
        params: &mut [u8],
    ) -> Result<u64, NvStatus> {
        if !matches!(descriptor.class, DEVICE | SUBDEVICE) {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        if parent.root != request.h_root || parent.handle != request.h_parent {
            return Err(NvStatus(0x36));
        }
        let slot = self
            .entries
            .iter()
            .position(Option::is_none)
            .ok_or(NvStatus::INSUFFICIENT_RESOURCES)?;
        let cookie = self.next_cookie;
        let next = cookie
            .checked_add(1)
            .ok_or(NvStatus::INSUFFICIENT_RESOURCES)?;
        let (instance, group, data, _access) = if descriptor.class == DEVICE {
            if parent.class != 0x41 {
                return Err(NvStatus(0x36));
            }
            let parameters = DeviceParams::decode(params)?;
            let group = self.registry.acquire_device(parameters.instance)?;
            group.lease().identity().map_err(|_| INVALID_STATE)?;
            let mut access = group.access()?;
            let snapshot = access.snapshot()?;
            Self::supported(snapshot)?;
            if snapshot.device_instance != parameters.instance {
                return Err(INVALID_STATE);
            }
            if snapshot.pending_recovery_96d {
                return Err(NvStatus(0x62));
            }
            let share = SavedShare::prepare(
                request.h_root,
                request.h_new,
                parameters,
                snapshot.share,
                &mut self.registry,
            )?;
            if parameters.flags & 0x6000 == 0x4000 {
                return Err(NvStatus::INVALID_ARGUMENT);
            }
            if self.registry.caller_privilege()? < 2 && !access.accessible()? {
                return Err(NvStatus(0x1b));
            }
            if snapshot.limit_fullchip_reset && snapshot.fullchip_reset_917 {
                return Err(NvStatus(0x10));
            }
            if !access.allocation_allowed(2)? {
                return Err(NvStatus(0xffff));
            }
            (parameters.instance, group, Data::Device { share }, access)
        } else {
            if parent.class != DEVICE {
                return Err(NvStatus(0x36));
            }
            let parent_slot = self.slot(parent).ok_or(INVALID_STATE)?;
            let device = self.entries[parent_slot].as_ref().ok_or(INVALID_STATE)?;
            let instance = match params.len() {
                0 => 0,
                4 => nv_rs_core::le::idx::u32(params, 0),
                _ => return Err(NvStatus::INVALID_ARGUMENT),
            };
            if instance >= 8 {
                return Err(NvStatus::INVALID_CLASS);
            }
            let group = self.registry.acquire_subdevice(&device.group, instance)?;
            group.lease().identity().map_err(|_| INVALID_STATE)?;
            let mut access = group.access()?;
            let snapshot = access.snapshot()?;
            Self::supported(snapshot)?;
            if snapshot.device_instance != device.instance {
                return Err(NvStatus::INVALID_CLASS);
            }
            if self.entries.iter().flatten().any(|e| {
                e.object.root == request.h_root
                    && e.object.parent == parent.handle
                    && e.object.class == SUBDEVICE
                    && e.instance == instance
            }) {
                return Err(NvStatus::INSUFFICIENT_RESOURCES);
            }
            if !access.allocation_allowed(4)? {
                return Err(NvStatus(0xffff));
            }
            let registration = access.register_subdevice(SubdeviceState {
                root: request.h_root,
                handle: request.h_new,
                device_handle: parent.handle,
                device_instance: device.instance,
                subdevice_instance: instance,
                notification_actions: [0; 198],
                notifier_memory_handle: 0,
                semaphore_memory_handle: 0,
                flag_6b2: false,
            })?;
            (instance, group, Data::Subdevice { registration }, access)
        };
        // No fallible call after a successful subdevice registration. Its
        // creator must validate removal at commit under the actual owner lock.
        if matches!(&data, Data::Device { .. }) {
            group.lease().identity().map_err(|_| INVALID_STATE)?;
        }
        let object = Object {
            root: request.h_root,
            handle: request.h_new,
            parent: parent.handle,
            class: descriptor.class,
            internal_class: descriptor.internal_class,
            cookie,
        };
        self.entries[slot] = Some(Entry {
            object,
            instance,
            group,
            data,
        });
        self.next_cookie = next;
        Ok(cookie)
    }
    fn destroy(&mut self, object: Object) -> Result<(), NvStatus> {
        let slot = self.slot(object).ok_or(INVALID_STATE)?;
        if self
            .entries
            .iter()
            .flatten()
            .any(|e| e.object.root == object.root && e.object.parent == object.handle)
        {
            return Err(INVALID_STATE);
        }
        let entry = self.entries[slot].as_mut().ok_or(INVALID_STATE)?;
        match &mut entry.data {
            Data::Device { share } => {
                if let Some(token) = share.vaspace {
                    self.registry.release_vaspace(token)?;
                    share.vaspace = None;
                }
            }
            Data::Subdevice { registration } => registration.close()?,
        }
        self.entries[slot] = None;
        Ok(())
    }
    fn control(&mut self, object: Object, request: &RmControl, params: &mut [u8]) -> NvStatus {
        let Some(slot) = self.slot(object) else {
            return INVALID_STATE;
        };
        let Some(entry) = self.entries[slot].as_mut() else {
            return INVALID_STATE;
        };
        if entry.group.lease().identity().is_err() {
            return INVALID_STATE;
        }
        if object.class == DEVICE && matches!(request.cmd, 0x801402 | 0x800292 | 0x800280) {
            let expected = match request.cmd {
                0x801402 => 3,
                0x800292 => rm_device_controls::CLASSLIST_BYTES,
                _ => 4,
            };
            if request.params_size as usize != expected || params.len() != expected {
                return NvStatus::INVALID_ARGUMENT;
            }
            let mut access = match entry.group.access() {
                Ok(a) => a,
                Err(e) => return e,
            };
            if request.cmd == 0x801402 {
                return match access.host_state() {
                    Ok(state) => rm_device_controls::host_caps_v2(params, state),
                    Err(e) => e,
                };
            }
            let api = access.api_lock_owned();
            if !api {
                return NvStatus(0x2f);
            }
            if request.cmd == 0x800292 {
                return match access.class_state() {
                    Ok(state) => rm_device_controls::class_list_v2(params, state, api),
                    Err(e) => e,
                };
            }
            let snapshot = match access.snapshot() {
                Ok(s) => s,
                Err(e) => return e,
            };
            nv_rs_core::le::idx::put_u32(params, 0, snapshot.gpu_mask.count_ones());
            return NvStatus::OK;
        }
        NvStatus::NOT_SUPPORTED
    }
}
impl<R: RegistryOwner, const N: usize> Drop for Devices<R, N> {
    fn drop(&mut self) {
        // Unclosed owners cannot safely drop live registrations. Normal file
        // close uses child-first ResourceBackend::destroy and retained retries.
        // Explicit misuse leaks its resources/module pins rather than UAF.
        for entry in &mut self.entries {
            if let Some(owner) = entry.take() {
                core::mem::forget(owner)
            }
        }
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use crate::{
        gpu::{self, KernelGpu, ProbeInfo},
        rm_device_controls::ClassEntry,
    };
    use core::{ffi::c_void, mem::MaybeUninit};
    use nv_rs_core::{
        device_share::{ClientIdentity, TokenValidation, ValidationContext},
        resources,
    };
    use std::{cell::RefCell, rc::Rc, vec::Vec};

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

    struct MockShared {
        snapshot: Snapshot,
        api_lock_owned: bool,
        host_state: HostState,
        rows: Vec<ClassEntry>,
        suppressed: Vec<u32>,
        accessible: bool,
        allowed_bits: u32,
        caller_privilege: u32,
        fail_subdevice_close: Option<NvStatus>,
        fail_release_vaspace: Option<NvStatus>,
        registered_subdevices: Vec<(u32, u32, u32, u32, u32)>,
        closed_subdevices: Vec<u32>,
        released_vaspaces: Vec<u64>,
    }

    impl MockShared {
        fn default_gv100() -> Self {
            Self {
                snapshot: Snapshot {
                    device_instance: 0,
                    gpu_mask: 1,
                    physical_index: 0,
                    subdevice_instance: 0,
                    runtime: RuntimeVariant::PfMonolithic,
                    firmware_client: false,
                    pending_recovery_96d: false,
                    limit_fullchip_reset: false,
                    fullchip_reset_917: false,
                    share: ShareFacts {
                        gpu_mask: 1,
                        vaspace_class: Some(0x90f1),
                        split_vas: false,
                        virtualized: false,
                        sriov: false,
                        default_client_share: 0,
                        pma_initialized: false,
                        pma_client_tables: false,
                    },
                },
                api_lock_owned: true,
                host_state: HostState {
                    kernel_bus_present: true,
                    chipset_io_coherent: false,
                    hostbridge_vendor: 0x10de,
                    hostbridge_device: 0x0800,
                    br04_present: true,
                },
                rows: std::vec![
                    ClassEntry {
                        class: 0x1001,
                        engine: 1,
                    },
                    ClassEntry {
                        class: 0x1001,
                        engine: 2,
                    },
                    ClassEntry {
                        class: 0x1002,
                        engine: 3,
                    },
                    ClassEntry {
                        class: 0x1003,
                        engine: 4,
                    },
                ],
                suppressed: std::vec![0x1002],
                accessible: true,
                allowed_bits: 2 | 4,
                caller_privilege: 1,
                fail_subdevice_close: None,
                fail_release_vaspace: None,
                registered_subdevices: Vec::new(),
                closed_subdevices: Vec::new(),
                released_vaspaces: Vec::new(),
            }
        }
    }

    struct MockSubdevice {
        handle: u32,
        shared: Rc<RefCell<MockShared>>,
    }

    impl SubdeviceRegistration for MockSubdevice {
        fn close(&mut self) -> Result<(), NvStatus> {
            let mut st = self.shared.borrow_mut();
            if let Some(err) = st.fail_subdevice_close {
                return Err(err);
            }
            st.closed_subdevices.push(self.handle);
            Ok(())
        }
    }

    struct MockAccess {
        shared: Rc<RefCell<MockShared>>,
        rows: Vec<ClassEntry>,
        suppressed: Vec<u32>,
    }

    impl GroupAccess for MockAccess {
        type Subdevice = MockSubdevice;

        fn snapshot(&mut self) -> Result<Snapshot, NvStatus> {
            Ok(self.shared.borrow().snapshot)
        }

        fn api_lock_owned(&self) -> bool {
            self.shared.borrow().api_lock_owned
        }

        fn host_state(&mut self) -> Result<HostState, NvStatus> {
            Ok(self.shared.borrow().host_state)
        }

        fn class_state(&mut self) -> Result<ClassState<'_>, NvStatus> {
            let st = self.shared.borrow();
            self.rows = st.rows.clone();
            self.suppressed = st.suppressed.clone();
            Ok(ClassState {
                rows: &self.rows,
                suppressed: &self.suppressed,
            })
        }

        fn accessible(&mut self) -> Result<bool, NvStatus> {
            Ok(self.shared.borrow().accessible)
        }

        fn allocation_allowed(&mut self, class_bit: u32) -> Result<bool, NvStatus> {
            Ok(self.shared.borrow().allowed_bits & class_bit != 0)
        }

        fn register_subdevice(
            &mut self,
            state: SubdeviceState,
        ) -> Result<Self::Subdevice, NvStatus> {
            self.shared.borrow_mut().registered_subdevices.push((
                state.root,
                state.handle,
                state.device_handle,
                state.device_instance,
                state.subdevice_instance,
            ));
            Ok(MockSubdevice {
                handle: state.handle,
                shared: Rc::clone(&self.shared),
            })
        }
    }

    struct MockGroup {
        lease: GpuLease,
        shared: Rc<RefCell<MockShared>>,
    }

    // SAFETY: Single-threaded host mock wraps a live `GpuLease` and deterministic test state.
    unsafe impl InitializedGroup for MockGroup {
        type Subdevice = MockSubdevice;
        type Access = MockAccess;

        fn lease(&self) -> &GpuLease {
            &self.lease
        }

        fn try_clone(&self) -> Result<Self, NvStatus> {
            Ok(Self {
                lease: self.lease.try_clone().map_err(|_| INVALID_STATE)?,
                shared: Rc::clone(&self.shared),
            })
        }

        fn access(&self) -> Result<Self::Access, NvStatus> {
            Ok(MockAccess {
                shared: Rc::clone(&self.shared),
                rows: Vec::new(),
                suppressed: Vec::new(),
            })
        }
    }

    struct MockRegistry {
        lease: GpuLease,
        shared: Rc<RefCell<MockShared>>,
    }

    impl TokenValidation for MockRegistry {
        fn validate_tokens(&mut self, _owner: u64, _current: u64) -> NvStatus {
            NvStatus::OK
        }
    }

    impl ClientSecurityServices for MockRegistry {
        fn context(&mut self) -> Result<ValidationContext, NvStatus> {
            Ok(ValidationContext {
                enabled: false,
                strict: false,
                caller: None,
            })
        }

        fn lookup_identity(&mut self, _client: u32) -> Result<ClientIdentity, NvStatus> {
            Ok(ClientIdentity {
                os_info: 0,
                token: 0,
            })
        }
    }

    impl RegistryOwner for MockRegistry {
        type Group = MockGroup;
        type Subdevice = MockSubdevice;

        fn acquire_device(&mut self, _instance: u32) -> Result<Self::Group, NvStatus> {
            Ok(MockGroup {
                lease: self.lease.try_clone().map_err(|_| INVALID_STATE)?,
                shared: Rc::clone(&self.shared),
            })
        }

        fn acquire_subdevice(
            &mut self,
            parent: &Self::Group,
            _instance: u32,
        ) -> Result<Self::Group, NvStatus> {
            parent.try_clone()
        }

        fn caller_privilege(&mut self) -> Result<u32, NvStatus> {
            Ok(self.shared.borrow().caller_privilege)
        }

        fn release_vaspace(&mut self, token: u64) -> Result<(), NvStatus> {
            let mut st = self.shared.borrow_mut();
            if let Some(err) = st.fail_release_vaspace {
                return Err(err);
            }
            st.released_vaspaces.push(token);
            Ok(())
        }
    }

    fn alloc_req(h_root: u32, h_parent: u32, h_new: u32, class: u32) -> RmAlloc {
        RmAlloc {
            h_root,
            h_parent,
            h_new,
            class,
            params: 0,
            rights: 0,
            params_size: 0,
            flags: 0,
            status: 0,
        }
    }

    fn ctrl_req(h_client: u32, h_object: u32, cmd: u32, params_size: u32) -> RmControl {
        RmControl {
            h_client,
            h_object,
            cmd,
            flags: 0,
            params: 0,
            params_size,
            status: 0,
        }
    }

    #[test]
    fn device_create_enforces_parent_snapshot_security_and_allocation_gates() {
        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5, true);
        let shared = Rc::new(RefCell::new(MockShared::default_gv100()));
        let mut devices = Devices::<MockRegistry, 4>::new(MockRegistry {
            lease: gv100.lease(),
            shared: Rc::clone(&shared),
        });
        assert_eq!(devices.live_count(), 0);

        let root_desc = resources::lookup(0x41).unwrap();
        let dev_desc = resources::lookup(DEVICE).unwrap();
        let root_obj = Object {
            root: 1,
            handle: 1,
            parent: 0,
            class: 0x41,
            internal_class: root_desc.internal_class,
            cookie: 0,
        };
        let req = alloc_req(1, 1, 0x10, DEVICE);

        // Unsupported class, parent mismatch, wrong parent class, bad param length.
        assert_eq!(
            devices.create(root_desc, root_obj, &req, &mut []),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(
            devices.create(dev_desc, root_obj, &alloc_req(2, 1, 0x10, DEVICE), &mut []),
            Err(NvStatus(0x36))
        );
        let bad_parent = Object {
            class: DEVICE,
            ..root_obj
        };
        assert_eq!(
            devices.create(dev_desc, bad_parent, &req, &mut []),
            Err(NvStatus(0x36))
        );
        assert_eq!(
            devices.create(dev_desc, root_obj, &req, &mut [0u8; 4]),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        // Unsupported runtime / firmware_client / virtualized / multi-GPU mask -> NOT_SUPPORTED.
        shared.borrow_mut().snapshot.runtime = RuntimeVariant::Vf;
        assert_eq!(
            devices.create(dev_desc, root_obj, &req, &mut []),
            Err(NvStatus::NOT_SUPPORTED)
        );
        shared.borrow_mut().snapshot.runtime = RuntimeVariant::PfMonolithic;
        shared.borrow_mut().snapshot.firmware_client = true;
        assert_eq!(
            devices.create(dev_desc, root_obj, &req, &mut []),
            Err(NvStatus::NOT_SUPPORTED)
        );
        shared.borrow_mut().snapshot.firmware_client = false;
        shared.borrow_mut().snapshot.share.virtualized = true;
        assert_eq!(
            devices.create(dev_desc, root_obj, &req, &mut []),
            Err(NvStatus::NOT_SUPPORTED)
        );
        shared.borrow_mut().snapshot.share.virtualized = false;
        shared.borrow_mut().snapshot.gpu_mask = 0x3;
        assert_eq!(
            devices.create(dev_desc, root_obj, &req, &mut []),
            Err(NvStatus::NOT_SUPPORTED)
        );

        // Invalid snapshot masks/indices/instance -> INVALID_STATE (0x40).
        shared.borrow_mut().snapshot.gpu_mask = 1;
        shared.borrow_mut().snapshot.physical_index = 32;
        assert_eq!(
            devices.create(dev_desc, root_obj, &req, &mut []),
            Err(INVALID_STATE)
        );
        shared.borrow_mut().snapshot.physical_index = 1;
        assert_eq!(
            devices.create(dev_desc, root_obj, &req, &mut []),
            Err(INVALID_STATE)
        );
        shared.borrow_mut().snapshot.physical_index = 0;
        shared.borrow_mut().snapshot.share.gpu_mask = 2;
        assert_eq!(
            devices.create(dev_desc, root_obj, &req, &mut []),
            Err(INVALID_STATE)
        );
        shared.borrow_mut().snapshot.share.gpu_mask = 1;
        shared.borrow_mut().snapshot.device_instance = 3;
        assert_eq!(
            devices.create(dev_desc, root_obj, &req, &mut []),
            Err(INVALID_STATE)
        );
        shared.borrow_mut().snapshot.device_instance = 0;

        // Pending recovery (0x62), disallowed flags (INVALID_ARGUMENT), privilege/accessible (0x1b),
        // fullchip reset (0x10), and allocation_allowed(2) (0xffff).
        shared.borrow_mut().snapshot.pending_recovery_96d = true;
        assert_eq!(
            devices.create(dev_desc, root_obj, &req, &mut []),
            Err(NvStatus(0x62))
        );
        shared.borrow_mut().snapshot.pending_recovery_96d = false;

        let mut bad_flags_params = [0u8; 56];
        nv_rs_core::le::idx::put_u32(&mut bad_flags_params, 16, 0x4000);
        assert_eq!(
            devices.create(dev_desc, root_obj, &req, &mut bad_flags_params),
            Err(NvStatus::INVALID_ARGUMENT)
        );

        shared.borrow_mut().accessible = false;
        shared.borrow_mut().caller_privilege = 1;
        assert_eq!(
            devices.create(dev_desc, root_obj, &req, &mut []),
            Err(NvStatus(0x1b))
        );
        // Privilege >= 2 bypasses !accessible.
        shared.borrow_mut().caller_privilege = 2;
        shared.borrow_mut().snapshot.limit_fullchip_reset = true;
        shared.borrow_mut().snapshot.fullchip_reset_917 = true;
        assert_eq!(
            devices.create(dev_desc, root_obj, &req, &mut []),
            Err(NvStatus(0x10))
        );
        shared.borrow_mut().snapshot.fullchip_reset_917 = false;
        shared.borrow_mut().allowed_bits = 0;
        assert_eq!(
            devices.create(dev_desc, root_obj, &req, &mut []),
            Err(NvStatus(0xffff))
        );
        shared.borrow_mut().allowed_bits = 2 | 4;

        // Valid create publishes device and supports group_for_object/saved_share.
        let cookie = devices.create(dev_desc, root_obj, &req, &mut []).unwrap();
        assert_eq!(cookie, 1);
        assert_eq!(devices.live_count(), 1);
        let dev_obj = Object {
            root: 1,
            handle: 0x10,
            parent: 1,
            class: DEVICE,
            internal_class: dev_desc.internal_class,
            cookie,
        };
        assert!(devices.group_for_object(dev_obj).is_ok());
        assert!(devices.saved_share(dev_obj).is_some());
        assert_eq!(devices.destroy(dev_obj), Ok(()));
        assert_eq!(devices.live_count(), 0);
    }

    #[test]
    fn subdevice_create_controls_and_child_first_destroy_with_retries() {
        let gv100 = GpuFixture::new(0x1400_0000, 0x1db5, true);
        let shared = Rc::new(RefCell::new(MockShared::default_gv100()));
        let mut devices = Devices::<MockRegistry, 3>::new(MockRegistry {
            lease: gv100.lease(),
            shared: Rc::clone(&shared),
        });

        let root_desc = resources::lookup(0x41).unwrap();
        let dev_desc = resources::lookup(DEVICE).unwrap();
        let sub_desc = resources::lookup(SUBDEVICE).unwrap();
        let root_obj = Object {
            root: 1,
            handle: 1,
            parent: 0,
            class: 0x41,
            internal_class: root_desc.internal_class,
            cookie: 0,
        };

        let dev_cookie = devices
            .create(dev_desc, root_obj, &alloc_req(1, 1, 0x10, DEVICE), &mut [])
            .unwrap();
        let dev_obj = Object {
            root: 1,
            handle: 0x10,
            parent: 1,
            class: DEVICE,
            internal_class: dev_desc.internal_class,
            cookie: dev_cookie,
        };

        // Subdevice validation gates: wrong parent class, bad params size, instance >= 8,
        // device_instance mismatch, allocation_allowed(4) denied.
        assert_eq!(
            devices.create(
                sub_desc,
                root_obj,
                &alloc_req(1, 1, 0x20, SUBDEVICE),
                &mut []
            ),
            Err(NvStatus(0x36))
        );
        assert_eq!(
            devices.create(
                sub_desc,
                dev_obj,
                &alloc_req(1, 0x10, 0x20, SUBDEVICE),
                &mut [0u8; 2]
            ),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        let mut bad_inst = [0u8; 4];
        nv_rs_core::le::idx::put_u32(&mut bad_inst, 0, 8);
        assert_eq!(
            devices.create(
                sub_desc,
                dev_obj,
                &alloc_req(1, 0x10, 0x20, SUBDEVICE),
                &mut bad_inst
            ),
            Err(NvStatus::INVALID_CLASS)
        );
        shared.borrow_mut().snapshot.device_instance = 1;
        assert_eq!(
            devices.create(
                sub_desc,
                dev_obj,
                &alloc_req(1, 0x10, 0x20, SUBDEVICE),
                &mut []
            ),
            Err(NvStatus::INVALID_CLASS)
        );
        shared.borrow_mut().snapshot.device_instance = 0;
        shared.borrow_mut().allowed_bits = 2;
        assert_eq!(
            devices.create(
                sub_desc,
                dev_obj,
                &alloc_req(1, 0x10, 0x20, SUBDEVICE),
                &mut []
            ),
            Err(NvStatus(0xffff))
        );
        shared.borrow_mut().allowed_bits = 2 | 4;

        // Create subdevice 0 (empty params -> instance 0) and subdevice 1 (4-byte params -> 1).
        let sub0_cookie = devices
            .create(
                sub_desc,
                dev_obj,
                &alloc_req(1, 0x10, 0x20, SUBDEVICE),
                &mut [],
            )
            .unwrap();
        let sub0_obj = Object {
            root: 1,
            handle: 0x20,
            parent: 0x10,
            class: SUBDEVICE,
            internal_class: sub_desc.internal_class,
            cookie: sub0_cookie,
        };
        assert!(devices.saved_share(sub0_obj).is_none());

        // Duplicate subdevice instance 0 under same parent -> INSUFFICIENT_RESOURCES.
        assert_eq!(
            devices.create(
                sub_desc,
                dev_obj,
                &alloc_req(1, 0x10, 0x21, SUBDEVICE),
                &mut []
            ),
            Err(NvStatus::INSUFFICIENT_RESOURCES)
        );

        let mut inst1 = [0u8; 4];
        nv_rs_core::le::idx::put_u32(&mut inst1, 0, 1);
        let sub1_cookie = devices
            .create(
                sub_desc,
                dev_obj,
                &alloc_req(1, 0x10, 0x21, SUBDEVICE),
                &mut inst1,
            )
            .unwrap();
        let sub1_obj = Object {
            root: 1,
            handle: 0x21,
            parent: 0x10,
            class: SUBDEVICE,
            internal_class: sub_desc.internal_class,
            cookie: sub1_cookie,
        };
        assert_eq!(devices.live_count(), 3);
        assert_eq!(
            shared.borrow().registered_subdevices,
            std::vec![(1, 0x20, 0x10, 0, 0), (1, 0x21, 0x10, 0, 1)]
        );
        // Table capacity N=3 is full -> INSUFFICIENT_RESOURCES.
        let mut inst2 = [0u8; 4];
        nv_rs_core::le::idx::put_u32(&mut inst2, 0, 2);
        assert_eq!(
            devices.create(
                sub_desc,
                dev_obj,
                &alloc_req(1, 0x10, 0x22, SUBDEVICE),
                &mut inst2
            ),
            Err(NvStatus::INSUFFICIENT_RESOURCES)
        );

        // Device controls: 0x801402 (host_caps_v2), 0x800292 (class_list_v2), 0x800280 (gpu count).
        let mut host_bad = [0u8; 2];
        assert_eq!(
            devices.control(dev_obj, &ctrl_req(1, 0x10, 0x801402, 2), &mut host_bad),
            NvStatus::INVALID_ARGUMENT
        );
        let mut host_out = [0xffu8; 3];
        assert_eq!(
            devices.control(dev_obj, &ctrl_req(1, 0x10, 0x801402, 3), &mut host_out),
            NvStatus::OK
        );
        assert_eq!(host_out, [0, 0, 0x60]);

        shared.borrow_mut().api_lock_owned = false;
        let mut class_out = [0u8; rm_device_controls::CLASSLIST_BYTES];
        assert_eq!(
            devices.control(
                dev_obj,
                &ctrl_req(
                    1,
                    0x10,
                    0x800292,
                    rm_device_controls::CLASSLIST_BYTES as u32
                ),
                &mut class_out
            ),
            NvStatus(0x2f)
        );
        let mut count_out = [0u8; 4];
        assert_eq!(
            devices.control(dev_obj, &ctrl_req(1, 0x10, 0x800280, 4), &mut count_out),
            NvStatus(0x2f)
        );

        shared.borrow_mut().api_lock_owned = true;
        assert_eq!(
            devices.control(
                dev_obj,
                &ctrl_req(
                    1,
                    0x10,
                    0x800292,
                    rm_device_controls::CLASSLIST_BYTES as u32
                ),
                &mut class_out
            ),
            NvStatus::OK
        );
        assert_eq!(nv_rs_core::le::idx::u32(&class_out, 0), 2);
        assert_eq!(nv_rs_core::le::idx::u32(&class_out, 4), 0x1001);
        assert_eq!(nv_rs_core::le::idx::u32(&class_out, 8), 0x1003);

        assert_eq!(
            devices.control(dev_obj, &ctrl_req(1, 0x10, 0x800280, 4), &mut count_out),
            NvStatus::OK
        );
        assert_eq!(nv_rs_core::le::idx::u32(&count_out, 0), 1);

        // Unsupported command and subdevice control -> NOT_SUPPORTED.
        assert_eq!(
            devices.control(dev_obj, &ctrl_req(1, 0x10, 0xdead_beef, 0), &mut []),
            NvStatus::NOT_SUPPORTED
        );
        assert_eq!(
            devices.control(sub0_obj, &ctrl_req(1, 0x20, 0x801402, 3), &mut host_out),
            NvStatus::NOT_SUPPORTED
        );

        // Child-first destroy: device cannot be destroyed while subdevices exist.
        assert_eq!(devices.destroy(dev_obj), Err(INVALID_STATE));

        // Subdevice close failure retains slot for retry.
        shared.borrow_mut().fail_subdevice_close = Some(NvStatus(0x55));
        assert_eq!(devices.destroy(sub0_obj), Err(NvStatus(0x55)));
        assert_eq!(devices.live_count(), 3);
        shared.borrow_mut().fail_subdevice_close = None;
        assert_eq!(devices.destroy(sub0_obj), Ok(()));
        assert_eq!(devices.destroy(sub1_obj), Ok(()));
        assert_eq!(shared.borrow().closed_subdevices, std::vec![0x20, 0x21]);
        assert_eq!(devices.live_count(), 1);

        // Removed GPU makes subsequent device controls fail INVALID_STATE.
        // SAFETY: Marks mock GPU removed before invoking control.
        unsafe { gpu::nv_rs_gpu_mark_removed(gv100.raw) };
        assert_eq!(
            devices.control(dev_obj, &ctrl_req(1, 0x10, 0x800280, 4), &mut count_out),
            INVALID_STATE
        );

        // Attach a saved vaspace token to exercise release_vaspace retry on device destroy.
        let dev_slot = devices.slot(dev_obj).unwrap();
        if let Data::Device { share } = &mut devices.entries[dev_slot].as_mut().unwrap().data {
            share.vaspace = Some(0x999);
        }
        shared.borrow_mut().fail_release_vaspace = Some(NvStatus(0x55));
        assert_eq!(devices.destroy(dev_obj), Err(NvStatus(0x55)));
        assert_eq!(devices.live_count(), 1);
        shared.borrow_mut().fail_release_vaspace = None;
        assert_eq!(devices.destroy(dev_obj), Ok(()));
        assert_eq!(shared.borrow().released_vaspaces, std::vec![0x999]);
        assert_eq!(devices.live_count(), 0);
    }
}
