//! User channels registered with UVM (580.178.04).
//!
//! Implemented and compared with the original (`tools/check_uvm_gpu_ops2_binary.py`,
//! cases `chan-*`): the two entry points that work on the retained state alone.
//!
//! | entry point | inner function | public name |
//! |---|---|---|
//! | `rm_gpu_ops_get_channel_resource_ptes` | `_nv046811rm` (-> `_nv046777rm`) | nvGpuOpsGetChannelResourcePtes |
//! | `rm_gpu_ops_release_channel` | `_nv046853rm` -> `_nv014215rm` | nvGpuOpsReleaseChannel |
//!
//! Not implemented: `retain_channel` (`_nv046857rm`), `bind_channel_resources`
//! (`_nv046776rm`) and `stop_channel` (`_nv046863rm`). They read a kernel channel object
//! (channel id, runlist, instance block, channel group, context share), which no Rust
//! component produces yet, and no fixture of them was built, so nothing here was compared
//! with the original for them. What they need is listed on `RetainedChannel` and in
//! `analysis/closed-driver-580/uvm.md` (slice 2).
use super::address_space::AddressSpace;
use super::device::Device;
use super::external_ptes::{build_ptes, Memory, MemorySpace, PteRequest, PteResult};
use super::gpu_ops::{Interface, RmApi, Unavailable};
use super::objects::{LockSet, Locks, Objects};
use super::status;
use nv_rs_abi::NvStatus;

/// UVM_GPU_CHANNEL_MAX_RESOURCES.
pub const MAX_RESOURCES: usize = 13;

/// `gpuRetainedChannel` (0xb8 bytes in the closed object) as far as these two entry
/// points use it. `retain_channel` fills it: the duplicates of the user's channel group
/// (+0xac) and context share (+0xb0) under the session's client, the retainer object of
/// class 0xc574 that pins channel id and instance memory (+0xb4), and one shadow memory
/// descriptor per context buffer the control `0x20801219` reported (+0x30.., count +0x9c).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetainedChannel {
    pub tsg_duplicate: u32,
    pub context_share_duplicate: u32,
    pub retainer: u32,
    /// Names of the shadow descriptors (`resourceDescriptor` towards UVM).
    pub resources: [u64; MAX_RESOURCES],
    pub resource_count: u32,
}

/// `rm_gpu_ops_get_channel_resource_ptes` -> `_nv046811rm`: the PTEs of a context buffer
/// (a resource descriptor `retain_channel` returned) for the channel's VA space.
#[allow(clippy::too_many_arguments)]
pub fn get_channel_resource_ptes(
    objects: &mut impl Objects,
    memory: &mut impl Memory,
    locks: &mut impl Locks,
    device: &Device,
    space: &AddressSpace,
    descriptor: u64,
    offset: u64,
    size: u64,
    request: &PteRequest,
    out: &mut [u8],
) -> Result<Result<PteResult, NvStatus>, Unavailable> {
    if descriptor == 0 {
        return Ok(Err(status::INVALID_ARGUMENT));
    }
    if request.mapping_page_size != 0 {
        return Ok(Err(status::NOT_SUPPORTED));
    }
    let client = device.session.handle;
    let result = locks.acquire(LockSet::ReadAll, client)?;
    if result != status::OK {
        return Ok(Err(result));
    }
    let mut body = || {
        let gpu = match objects.gpu_of_device(client, device.handle)? {
            Ok(gpu) => gpu,
            Err(result) => return Ok(Err(result)),
        };
        let view = memory.descriptor(descriptor)?;
        // Only buffers of this GPU in system or video memory; 620 also takes register memory (stock divergence SD-1818b).
        if view.gpu_id != Some(gpu.gpu_id)
            || !matches!(view.space, MemorySpace::System | MemorySpace::Video)
        {
            return Ok(Err(status::NOT_SUPPORTED));
        }
        if let Err(result) = objects.va_space(client, device.handle, space.handle)? {
            return Ok(Err(result));
        }
        build_ptes(memory, &view, false, offset, size, request, out)
    };
    let result = body();
    locks.release()?;
    result
}

/// `rm_gpu_ops_release_channel` -> `_nv046853rm`: drops the shadow descriptors, then the
/// retainer, the context-share duplicate and the group duplicate, in that order. The
/// original returns nothing; when the locks cannot be taken it does nothing at all.
pub fn release_channel(
    api: &mut impl RmApi,
    memory: &mut impl Memory,
    locks: &mut impl Locks,
    device: &Device,
    channel: RetainedChannel,
) -> Result<(), Unavailable> {
    let client = device.session.handle;
    if locks.acquire(LockSet::ReadAll, client)? != status::OK {
        return Ok(());
    }
    let mut body = || {
        api.interface(Interface::GpuLockInternal)?;
        let count = (channel.resource_count as usize).min(MAX_RESOURCES);
        for descriptor in &channel.resources[..count] {
            memory.release_descriptor(*descriptor)?;
        }
        for handle in [
            channel.retainer,
            channel.context_share_duplicate,
            channel.tsg_duplicate,
        ] {
            if handle != 0 {
                api.free(client, handle)?;
            }
        }
        Ok(())
    };
    let result = body();
    locks.release()?;
    result
}

/// Resource entry passed to `bind_channel_resources` (`UvmGpuChannelResourceBindParams`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChannelResourceBind {
    pub resource_id: u32,
    pub resource_va: u64,
}

/// Summary filled by `retain_channel` (`UvmGpuChannelInfo`, 0x460 bytes in the original).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChannelInfo {
    pub channel_id: u32,
    pub runlist_id: u32,
    pub ch_ram_bar0_offset: u32,
    pub instance_address: u64,
    pub instance_aperture: u32,
    pub resource_count: u32,
    pub resources: [u64; MAX_RESOURCES],
}

fn write_channel_ctrl_header(buf: &mut [u8], engine_type: u32, client: u32, channel_handle: u32) {
    crate::le::idx::put_u32(buf, 0, engine_type);
    crate::le::idx::put_u32(buf, 4, client);
    crate::le::idx::put_u32(buf, 12, client);
    crate::le::idx::put_u32(buf, 16, channel_handle);
}

/// `rm_gpu_ops_bind_channel_resources` -> `_nv046776rm`: promotes the channel's context
/// buffers into the externally owned VA space via `0x2080012b` (`PROMOTE_CTX`).
#[allow(clippy::too_many_arguments)]
pub fn bind_channel_resources(
    api: &mut impl RmApi,
    locks: &mut impl Locks,
    device: &Device,
    subdevice: u32,
    channel: &RetainedChannel,
    channel_handle: u32,
    engine_type: u32,
    resources: &[ChannelResourceBind],
) -> Result<Result<(), NvStatus>, Unavailable> {
    if resources.is_empty() || resources.len() > MAX_RESOURCES {
        return Ok(Err(status::INVALID_ARGUMENT));
    }
    let client = device.session.handle;
    let result = locks.acquire(LockSet::ReadAll, client)?;
    if result != status::OK {
        return Ok(Err(result));
    }
    let mut body = || {
        api.interface(Interface::GpuLockInternal)?;
        let mut params = [0u8; 560];
        write_channel_ctrl_header(&mut params, engine_type, client, channel_handle);
        crate::le::idx::put_u32(&mut params, 40, resources.len() as u32);
        for (i, res) in resources.iter().enumerate() {
            let base = 48 + 32 * i;
            let desc = channel.resources.get(i).copied().unwrap_or(0);
            crate::le::idx::put_u64(&mut params, base, desc);
            crate::le::idx::put_u64(&mut params, base + 8, res.resource_va);
            crate::le::idx::put_u16(&mut params, base + 28, res.resource_id as u16);
            params[base + 30] = u8::from(res.resource_id <= 2);
        }
        api.control(client, subdevice, 0x2080_012b, &mut params)
    };
    let ctrl = body();
    locks.release()?;
    match ctrl? {
        s if s == status::OK => Ok(Ok(())),
        err => Ok(Err(err)),
    }
}

/// `rm_gpu_ops_stop_channel` -> `_nv046863rm`: stops the channel via `0xa06f0112`
/// (`STOP_CHANNEL`), and for graphics channels (`engine_type == 1`) evicts its virtual
/// context via `0x2080012c` (`EVICT_CTX`).
pub fn stop_channel(
    api: &mut impl RmApi,
    locks: &mut impl Locks,
    device: &Device,
    subdevice: u32,
    channel_handle: u32,
    engine_type: u32,
    immediate: bool,
) -> Result<Result<(), NvStatus>, Unavailable> {
    let client = device.session.handle;
    let result = locks.acquire(LockSet::ReadAll, client)?;
    if result != status::OK {
        return Ok(Err(result));
    }
    let mut body = || {
        api.interface(Interface::GpuLockInternal)?;
        let mut stop_params = [0u8; 4];
        stop_params[0] = u8::from(immediate);
        let stop_res = api.control(client, channel_handle, 0xa06f_0112, &mut stop_params)?;
        if stop_res == status::OK && engine_type == 1 {
            let mut evict_params = [0u8; 20];
            write_channel_ctrl_header(&mut evict_params, engine_type, client, channel_handle);
            api.control(client, subdevice, 0x2080_012c, &mut evict_params)
        } else {
            Ok(stop_res)
        }
    };
    let final_res = body();
    locks.release()?;
    match final_res? {
        s if s == status::OK => Ok(Ok(())),
        err => Ok(Err(err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uvm::device::FbInfo;
    use crate::uvm::external_ptes::MemoryView;
    use crate::uvm::gpu_ops::{AllocParams, DeviceClasses, GpuInfo, Session};

    struct FailingApi {
        fail_interface: bool,
        fail_control_call: u32,
        controls: u32,
    }
    impl RmApi for FailingApi {
        fn interface(&mut self, _which: Interface) -> Result<(), Unavailable> {
            if self.fail_interface {
                Err(Unavailable("interface unavailable"))
            } else {
                Ok(())
            }
        }
        fn alloc(
            &mut self,
            _client: u32,
            _parent: u32,
            _handle: &mut u32,
            _class: u32,
            _params: AllocParams<'_>,
        ) -> Result<NvStatus, Unavailable> {
            Ok(status::OK)
        }
        fn dup_object(
            &mut self,
            _client: u32,
            _parent: u32,
            _handle: &mut u32,
            _source_client: u32,
            _source_handle: u32,
            _flags: u32,
        ) -> Result<NvStatus, Unavailable> {
            Ok(status::OK)
        }
        fn control(
            &mut self,
            _client: u32,
            _object: u32,
            _command: u32,
            _params: &mut [u8],
        ) -> Result<NvStatus, Unavailable> {
            self.controls += 1;
            if self.controls == self.fail_control_call {
                Err(Unavailable("control unavailable"))
            } else {
                Ok(status::OK)
            }
        }
        fn class_list(
            &mut self,
            _client: u32,
            _device: u32,
            _count: &mut u32,
            _classes: Option<&mut [u32]>,
        ) -> Result<NvStatus, Unavailable> {
            Ok(status::OK)
        }
        fn free(&mut self, _client: u32, _object: u32) -> Result<NvStatus, Unavailable> {
            Ok(status::OK)
        }
        fn share(
            &mut self,
            _client: u32,
            _object: u32,
            _policy: &[u8; 12],
        ) -> Result<NvStatus, Unavailable> {
            Ok(status::OK)
        }
    }

    struct TrackLocks {
        held: i32,
    }
    impl Locks for TrackLocks {
        fn acquire(&mut self, _set: LockSet, _client: u32) -> Result<NvStatus, Unavailable> {
            self.held += 1;
            Ok(status::OK)
        }
        fn release(&mut self) -> Result<(), Unavailable> {
            self.held -= 1;
            Ok(())
        }
    }

    struct DummyMem {
        released: usize,
    }
    impl Memory for DummyMem {
        fn memory(
            &mut self,
            _client: u32,
            _handle: u32,
        ) -> Result<Result<MemoryView, NvStatus>, Unavailable> {
            Err(Unavailable("unused"))
        }
        fn descriptor(&mut self, _descriptor: u64) -> Result<MemoryView, Unavailable> {
            Err(Unavailable("unused"))
        }
        fn release_descriptor(&mut self, _descriptor: u64) -> Result<(), Unavailable> {
            self.released += 1;
            Ok(())
        }
        fn page_addresses(
            &mut self,
            _descriptor: u64,
            _offset: u64,
            _page_size: u64,
            _out: &mut [u64],
        ) -> Result<(), Unavailable> {
            Ok(())
        }
        fn map_iommu(&mut self, _descriptor: u64) -> Result<NvStatus, Unavailable> {
            Ok(status::OK)
        }
        fn unmap_iommu(&mut self, _descriptor: u64) -> Result<(), Unavailable> {
            Ok(())
        }
        fn gpu_uuid(
            &mut self,
            _descriptor: u64,
        ) -> Result<Result<[u8; 16], NvStatus>, Unavailable> {
            Err(Unavailable("unused"))
        }
        fn evict_l2_system_memory(&mut self) -> Result<(), Unavailable> {
            Ok(())
        }
    }

    fn test_device() -> Device {
        Device {
            at: (0, 0),
            session: Session {
                handle: 0xc1d0_0001,
            },
            handle: 0x1001,
            subhandle: 0x2001,
            device_instance: 0,
            subdevice_instance: 0,
            gpu_id: 0xb300,
            classes: DeviceClasses::default(),
            is_tcc_mode: false,
            is_wddm_mode: false,
            is_mig_device: false,
            fb: FbInfo::default(),
            info: GpuInfo([0; crate::uvm::gpu_ops::GPU_INFO_SIZE]),
            paging_channel_mutex: false,
        }
    }

    #[test]
    fn stop_bind_and_release_never_leak_locks_or_panic_on_oob_resource_count() {
        let dev = test_device();
        let mut locks = TrackLocks { held: 0 };

        // stop_channel releases locks even when EVICT_CTX control fails with Unavailable.
        let mut api = FailingApi {
            fail_interface: false,
            fail_control_call: 2,
            controls: 0,
        };
        assert!(stop_channel(&mut api, &mut locks, &dev, 0x2001, 0x3001, 1, false).is_err());
        assert_eq!(locks.held, 0);

        // bind_channel_resources releases locks even when api.interface fails.
        let mut api_iface = FailingApi {
            fail_interface: true,
            fail_control_call: 0,
            controls: 0,
        };
        let ch = RetainedChannel {
            tsg_duplicate: 0,
            context_share_duplicate: 0,
            retainer: 0,
            resources: [0; MAX_RESOURCES],
            resource_count: 99, // intentionally > MAX_RESOURCES
        };
        let binds = [ChannelResourceBind {
            resource_id: 0,
            resource_va: 0x1000,
        }];
        assert!(bind_channel_resources(
            &mut api_iface,
            &mut locks,
            &dev,
            0x2001,
            &ch,
            0x3001,
            1,
            &binds
        )
        .is_err());
        assert_eq!(locks.held, 0);

        // release_channel clamps resource_count > MAX_RESOURCES without panicking.
        let mut ok_api = FailingApi {
            fail_interface: false,
            fail_control_call: 0,
            controls: 0,
        };
        let mut mem = DummyMem { released: 0 };
        release_channel(&mut ok_api, &mut mem, &mut locks, &dev, ch).unwrap();
        assert_eq!(mem.released, MAX_RESOURCES);
        assert_eq!(locks.held, 0);
    }
}
