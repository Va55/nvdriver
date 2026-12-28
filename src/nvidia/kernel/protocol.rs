//! Safe copied-buffer control protocol. Never dereferences wire pointers.
use nv_rs_abi::{AllocOsEvent, FreeOsEvent, NvStatus, RmControl, Wire};
use nv_rs_core::events::{EventError, EventTable, FileHandle};
pub const OUTER_MAX: usize = 16_384;
pub const EINVAL: i32 = -22;
pub const ENOTTY: i32 = -25;
pub const ENOSPC: i32 = -28;
pub const MAX_FILES: usize = 64;
pub const MAX_EVENTS: usize = 256;
pub struct Device {
    events: EventTable<MAX_EVENTS, MAX_FILES>,
}
pub struct File {
    pub(crate) handle: Option<FileHandle>,
    rm: nv_rs_core::rm::PerFileRm<64>,
    negotiated_version: [u8; 64],
    negotiated_version_len: u8,
}
pub static EMPTY_FILE: File = File {
    handle: None,
    rm: nv_rs_core::rm::PerFileRm::new(),
    negotiated_version: [0; 64],
    negotiated_version_len: 0,
};
impl Device {
    pub const fn new() -> Self {
        Self {
            events: EventTable::new(),
        }
    }
    pub fn open_handle(&mut self) -> Result<FileHandle, i32> {
        self.events.open_file().map_err(|_| ENOSPC)
    }
    pub fn close(&mut self, file: &mut File) -> i32 {
        let Some(h) = file.handle else { return EINVAL };
        if file.rm.close().is_err() {
            return -16;
        }
        match self.events.close_file(h) {
            Ok(()) => {
                file.handle = None;
                file.negotiated_version[0] = 0;
                file.negotiated_version_len = 0;
                0
            }
            Err(_) => -16,
        }
    }
    pub fn rm_preflight(&mut self, file: &mut File, command: u32, bytes: &mut [u8]) -> i32 {
        if file.handle.is_none() {
            return EINVAL;
        }
        if command != 0x2a {
            return 0;
        }
        match nv_rs_core::transport::preflight_control(bytes, &mut file.rm) {
            Ok(true) => 1,
            Ok(false) => 0,
            Err(_) => EINVAL,
        }
    }
    pub fn rm_ioctl(
        &mut self,
        file: &mut File,
        command: u32,
        bytes: &mut [u8],
        nested: Option<&mut [u8]>,
    ) -> i32 {
        if file.handle.is_none() {
            return EINVAL;
        }
        let root_free = if command == 0x29 {
            nv_rs_abi::RmFree::decode(bytes)
                .ok()
                .filter(|r| r.h_root == r.h_object)
                .map(|r| r.h_root)
        } else {
            None
        };
        let result = rm_ioctl(command, bytes, nested, &mut file.rm);
        if result == 0 {
            if let Some(root) = root_free {
                if nv_rs_abi::RmFree::decode(bytes).is_ok_and(|r| r.status == 0) {
                    self.events.purge_client(root);
                }
            }
        }
        result
    }
    pub fn ioctl(&mut self, file: &mut File, command: u32, bytes: &mut [u8]) -> i32 {
        let Some(h) = file.handle else { return EINVAL };
        if bytes.len() > OUTER_MAX {
            return EINVAL;
        }
        match command {
            200 => nv_rs_core::inventory::card_info(bytes, &nv_rs_core::inventory::EmptyInventory),
            210 => version_check(file, bytes),
            206 => {
                let Ok(mut request) = AllocOsEvent::decode(bytes) else {
                    return EINVAL;
                };
                request.status = match self.events.allocate(h, request.h_client, request.fd) {
                    Ok(_) => 0,
                    Err(EventError::Duplicate | EventError::Capacity | EventError::Overflow) => {
                        0x1a
                    }
                    Err(_) => 0x1f,
                };
                if request.encode(bytes).is_err() {
                    return EINVAL;
                }
                0
            }
            207 => {
                let Ok(mut request) = FreeOsEvent::decode(bytes) else {
                    return EINVAL;
                };
                request.status = match self.events.free(request.h_client, request.fd) {
                    Ok(()) => 0,
                    Err(_) => 0x28,
                };
                if request.encode(bytes).is_err() {
                    return EINVAL;
                }
                0
            }
            0x2a => {
                let Ok(mut request) = RmControl::decode(bytes) else {
                    return EINVAL;
                };
                request.status = nv_rs_core::controls::unsupported_device_control(request.cmd).0;
                if request.encode(bytes).is_err() {
                    return EINVAL;
                }
                0
            }
            _ => ENOTTY,
        }
    }
}
pub fn version_check(file: &mut File, bytes: &mut [u8]) -> i32 {
    let _ver_guard = crate::rmapi_node::VersionLockGuard::acquire();
    let cur_len = usize::from(file.negotiated_version_len).min(63);
    let mut cur_buf = [0u8; 64];
    nv_rs_core::le::idx::copy(&mut cur_buf[..cur_len], &file.negotiated_version[..cur_len]);
    let per_file = (cur_len > 0).then_some(&cur_buf[..cur_len]);
    nv_rs_core::rmapi::client::global_version_store().perform_version_check(
        bytes,
        per_file,
        |negotiated| {
            let len = negotiated.len().min(63);
            if len == 0 {
                return false;
            }
            nv_rs_core::le::idx::copy(&mut file.negotiated_version[..len], &negotiated[..len]);
            file.negotiated_version[len] = 0;
            file.negotiated_version_len = len as u8;
            true
        },
    )
}
// Keep the status import checked against the core's explicit unsupported result.
const _: u32 = NvStatus::NOT_SUPPORTED.0;

/// Compute a single nested copy from the captured top-level wrapper. Serialized
/// and requested-rights operations are rejected by dispatch without following
/// any pointers. This planning call never changes driver state.
pub fn nested_plan(command: u32, bytes: &[u8]) -> Result<(u64, usize), i32> {
    let (pointer, length) = match command {
        0x2a => {
            let args = RmControl::decode(bytes).map_err(|_| EINVAL)?;
            if nv_rs_core::transport::is_null_control(args.cmd)
                || nv_rs_core::transport::control_flags_status(args.cmd, args.flags).is_some()
            {
                return Ok((0, 0));
            }
            if args.params == 0 && args.params_size != 0 {
                return Ok((0, 0));
            }
            (args.params, args.params_size as usize)
        }
        0x2b => {
            let args = nv_rs_core::transport::decode_alloc(bytes).map_err(|_| EINVAL)?;
            if args.flags != 0 || args.rights != 0 {
                return Ok((0, 0));
            }
            let class = if matches!(args.class, 0 | 1 | 0x41) {
                0x41
            } else {
                args.class
            };
            // the active interface's size, as the server's alloc checks it
            match nv_rs_core::rmapi::abi::parameter_size(class, args.params != 0) {
                Ok(length) => (args.params, length as usize),
                Err(_) => return Ok((0, 0)),
            }
        }
        0x29 => {
            if bytes.len() != 16 {
                return Err(EINVAL);
            }
            return Ok((0, 0));
        }
        _ => return Err(ENOTTY),
    };
    if length != 0 && pointer.checked_add(length as u64).is_none() {
        return Err(-75); // EOVERFLOW: adapter maps failed address range to NV1e.
    }
    Ok((pointer, length))
}

pub fn rm_ioctl<B: nv_rs_core::transport::RmBackend>(
    command: u32,
    bytes: &mut [u8],
    nested: Option<&mut [u8]>,
    backend: &mut B,
) -> i32 {
    use nv_rs_core::transport::{dispatch, TransportError};
    let request = match command {
        0x29 => nv_rs_abi::RM_FREE_IOCTL,
        0x2a => nv_rs_abi::RM_CONTROL_IOCTL,
        0x2b => {
            if bytes.len() == 32 {
                nv_rs_core::transport::RM_ALLOC_LEGACY_IOCTL
            } else {
                nv_rs_abi::RM_ALLOC_IOCTL
            }
        }
        _ => return ENOTTY,
    };
    match dispatch(request, bytes, nested, backend) {
        Ok(_) => 0,
        Err(TransportError::UnsupportedRequest) => ENOTTY,
        Err(_) => EINVAL,
    }
}

/// Nested RM copy faults use the NV status channel; only the outer wrapper
/// copy is a Linux transport failure. Preserve a pre-existing operation error
/// if output copy also fails (rmapi epilogue cpStatus ordering).
pub fn nested_copy_error(command: u32, bytes: &mut [u8], output: bool) -> i32 {
    let offset = match (command, bytes.len()) {
        (0x2a, 32) | (0x2b, 32) => 28,
        (0x2b, 48) => 40,
        _ => return EINVAL,
    };
    let status = nv_rs_core::le::idx::u32(bytes, offset);
    if !output || status == 0 {
        nv_rs_core::le::idx::put_u32(bytes, offset, 0x1e);
    }
    0
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use nv_rs_abi::{RmAlloc, RmFree};
    use std::vec;

    fn make_file(handle: Option<FileHandle>) -> File {
        File {
            handle,
            rm: nv_rs_core::rm::PerFileRm::new(),
            negotiated_version: [0; 64],
            negotiated_version_len: 0,
        }
    }

    #[test]
    fn nested_plan_covers_control_alloc_free_overflow_and_unknown() {
        // 0x2a: short buffer -> EINVAL.
        assert_eq!(nested_plan(0x2a, &[0u8; 8]), Err(EINVAL));

        // 0x2a: null control cmd -> (0, 0) even with non-zero params.
        let mut ctrl = RmControl {
            h_client: 1,
            h_object: 1,
            cmd: 0,
            flags: 0,
            params: 0x1000,
            params_size: 16,
            status: 0,
        };
        let mut buf32 = [0u8; 32];
        ctrl.encode(&mut buf32).unwrap();
        assert_eq!(nested_plan(0x2a, &buf32), Ok((0, 0)));

        // 0x2a: non-null control with params == 0 and params_size != 0 -> (0, 0).
        ctrl.cmd = 0x0000_0101;
        ctrl.params = 0;
        ctrl.params_size = 16;
        ctrl.encode(&mut buf32).unwrap();
        assert_eq!(nested_plan(0x2a, &buf32), Ok((0, 0)));

        // 0x2a: valid non-null control returns (params, params_size).
        ctrl.params = 0x7000_0000;
        ctrl.params_size = 24;
        ctrl.encode(&mut buf32).unwrap();
        assert_eq!(nested_plan(0x2a, &buf32), Ok((0x7000_0000, 24)));

        // 0x2a: pointer + length overflow -> -75 (EOVERFLOW).
        ctrl.params = u64::MAX - 3;
        ctrl.params_size = 16;
        ctrl.encode(&mut buf32).unwrap();
        assert_eq!(nested_plan(0x2a, &buf32), Err(-75));

        // 0x2b: RmAlloc 48-byte wrapper.
        assert_eq!(nested_plan(0x2b, &[0u8; 8]), Err(EINVAL));
        let mut alloc = RmAlloc {
            h_root: 0,
            h_parent: 0,
            h_new: 0,
            class: 0, // remapped to 0x41 (root client)
            flags: 0,
            params: 0x4000,
            params_size: 0,
            rights: 0,
            status: 0,
        };
        let mut buf48 = [0u8; 48];
        alloc.encode(&mut buf48).unwrap();
        let expected_size =
            nv_rs_core::rmapi::abi::parameter_size(0x41, true).unwrap() as usize;
        assert_eq!(nested_plan(0x2b, &buf48), Ok((0x4000, expected_size)));

        // Non-zero flags or rights suppress nested copy -> (0, 0).
        alloc.flags = 1;
        alloc.encode(&mut buf48).unwrap();
        assert_eq!(nested_plan(0x2b, &buf48), Ok((0, 0)));
        alloc.flags = 0;
        alloc.rights = 1;
        alloc.encode(&mut buf48).unwrap();
        assert_eq!(nested_plan(0x2b, &buf48), Ok((0, 0)));

        // Unknown class -> (0, 0).
        alloc.rights = 0;
        alloc.class = 0xdead_beef;
        alloc.encode(&mut buf48).unwrap();
        assert_eq!(nested_plan(0x2b, &buf48), Ok((0, 0)));

        // Overflow on 0x2b -> -75 (expected_size for class 0x41 must be non-zero).
        assert!(expected_size > 0);
        alloc.class = 0x41;
        alloc.params = u64::MAX;
        alloc.encode(&mut buf48).unwrap();
        assert_eq!(nested_plan(0x2b, &buf48), Err(-75));

        // 0x29: RmFree requires exact 16-byte buffer.
        assert_eq!(nested_plan(0x29, &[0u8; 12]), Err(EINVAL));
        assert_eq!(nested_plan(0x29, &[0u8; 16]), Ok((0, 0)));

        // Unknown ioctl command -> ENOTTY.
        assert_eq!(nested_plan(0x99, &[0u8; 16]), Err(ENOTTY));
    }

    #[test]
    fn nested_copy_error_sets_or_preserves_status_by_direction() {
        // Invalid (command, len) pairs return EINVAL.
        let mut short = [0u8; 16];
        assert_eq!(nested_copy_error(0x2a, &mut short, false), EINVAL);
        assert_eq!(nested_copy_error(0x29, &mut short, false), EINVAL);

        // (0x2a, 32): output=true with status==0 writes 0x1e at offset 28.
        let mut ctrl32 = [0u8; 32];
        assert_eq!(nested_copy_error(0x2a, &mut ctrl32, true), 0);
        assert_eq!(nv_rs_core::le::idx::u32(&ctrl32, 28), 0x1e);

        // (0x2a, 32): output=true with pre-existing non-zero status preserves it.
        nv_rs_core::le::idx::put_u32(&mut ctrl32, 28, 0x28);
        assert_eq!(nested_copy_error(0x2a, &mut ctrl32, true), 0);
        assert_eq!(nv_rs_core::le::idx::u32(&ctrl32, 28), 0x28);

        // (0x2a, 32): output=false (input copy fault) always writes 0x1e.
        assert_eq!(nested_copy_error(0x2a, &mut ctrl32, false), 0);
        assert_eq!(nv_rs_core::le::idx::u32(&ctrl32, 28), 0x1e);

        // (0x2b, 32) legacy wrapper uses offset 28; (0x2b, 48) uses offset 40.
        let mut alloc32 = [0u8; 32];
        assert_eq!(nested_copy_error(0x2b, &mut alloc32, false), 0);
        assert_eq!(nv_rs_core::le::idx::u32(&alloc32, 28), 0x1e);

        let mut alloc48 = [0u8; 48];
        nv_rs_core::le::idx::put_u32(&mut alloc48, 40, 0x33);
        assert_eq!(nested_copy_error(0x2b, &mut alloc48, true), 0);
        assert_eq!(nv_rs_core::le::idx::u32(&alloc48, 40), 0x33);
        assert_eq!(nested_copy_error(0x2b, &mut alloc48, false), 0);
        assert_eq!(nv_rs_core::le::idx::u32(&alloc48, 40), 0x1e);
    }

    #[test]
    fn device_file_events_rm_root_purge_and_slot_capacity() {
        let mut dev = Device::new();
        let mut closed = make_file(None);
        let mut dummy = [0u8; 16];
        assert_eq!(dev.close(&mut closed), EINVAL);
        assert_eq!(dev.rm_preflight(&mut closed, 0x2a, &mut dummy), EINVAL);
        assert_eq!(dev.rm_ioctl(&mut closed, 0x29, &mut dummy, None), EINVAL);
        assert_eq!(dev.ioctl(&mut closed, 206, &mut dummy), EINVAL);

        let h = dev.open_handle().expect("open first handle");
        let mut file = make_file(Some(h));

        // Oversized buffer and unknown command rejection.
        let mut too_big = vec![0u8; OUTER_MAX + 1];
        assert_eq!(dev.ioctl(&mut file, 200, &mut too_big), EINVAL);
        assert_eq!(dev.ioctl(&mut file, 999, &mut dummy), ENOTTY);

        // Non-0x2a rm_preflight is a no-op returning 0; bad 0x2a buffer returns EINVAL.
        assert_eq!(dev.rm_preflight(&mut file, 0x29, &mut dummy), 0);
        assert_eq!(dev.rm_preflight(&mut file, 0x2a, &mut dummy), EINVAL);

        // Allocate a real RM root client via 0x2b.
        let mut alloc_buf = [0u8; 48];
        RmAlloc {
            h_root: 0,
            h_parent: 0,
            h_new: 0,
            class: 0x41,
            flags: 0,
            params: 0,
            params_size: 0,
            rights: 0,
            status: 0,
        }
        .encode(&mut alloc_buf)
        .unwrap();
        assert_eq!(dev.rm_ioctl(&mut file, 0x2b, &mut alloc_buf, None), 0);
        let alloc_reply = RmAlloc::decode(&alloc_buf).unwrap();
        assert_eq!(alloc_reply.status, 0);
        let root_client = alloc_reply.h_new;
        assert_ne!(root_client, 0);

        // Allocate an OS event on that root client (206), verify duplicate -> 0x1a.
        let mut ev_buf = [0u8; 16];
        AllocOsEvent {
            h_client: root_client,
            h_device: 0,
            fd: 7,
            status: 0,
        }
        .encode(&mut ev_buf)
        .unwrap();
        assert_eq!(dev.ioctl(&mut file, 206, &mut ev_buf), 0);
        assert_eq!(AllocOsEvent::decode(&ev_buf).unwrap().status, 0);

        assert_eq!(dev.ioctl(&mut file, 206, &mut ev_buf), 0);
        assert_eq!(AllocOsEvent::decode(&ev_buf).unwrap().status, 0x1a);

        // Freeing the root client via rm_ioctl(0x29) purges its OS events automatically.
        let mut free_rm_buf = [0u8; 16];
        RmFree {
            h_root: root_client,
            h_parent: root_client,
            h_object: root_client,
            status: 0,
        }
        .encode(&mut free_rm_buf)
        .unwrap();
        assert_eq!(dev.rm_ioctl(&mut file, 0x29, &mut free_rm_buf, None), 0);
        assert_eq!(RmFree::decode(&free_rm_buf).unwrap().status, 0);

        // Attempting to free the already-purged OS event via 207 returns status 0x28.
        let mut free_ev_buf = [0u8; 16];
        FreeOsEvent {
            h_client: root_client,
            h_device: 0,
            fd: 7,
            status: 0,
        }
        .encode(&mut free_ev_buf)
        .unwrap();
        assert_eq!(dev.ioctl(&mut file, 207, &mut free_ev_buf), 0);
        assert_eq!(FreeOsEvent::decode(&free_ev_buf).unwrap().status, 0x28);

        // Direct 0x2a on Device::ioctl returns unsupported control status in-band.
        let mut ctrl_buf = [0u8; 32];
        RmControl {
            h_client: 1,
            h_object: 1,
            cmd: 0x0080_0201,
            flags: 0,
            params: 0,
            params_size: 0,
            status: 0,
        }
        .encode(&mut ctrl_buf)
        .unwrap();
        assert_eq!(dev.ioctl(&mut file, 0x2a, &mut ctrl_buf), 0);
        assert_eq!(RmControl::decode(&ctrl_buf).unwrap().status, NvStatus::NOT_SUPPORTED.0);

        // Exhaust remaining MAX_FILES - 1 handles -> ENOSPC; closing `file` frees a slot.
        let mut others = vec::Vec::new();
        for _ in 1..MAX_FILES {
            others.push(make_file(Some(dev.open_handle().expect("open slot"))));
        }
        assert_eq!(dev.open_handle(), Err(ENOSPC));

        file.negotiated_version[0] = b'5';
        file.negotiated_version_len = 1;
        assert_eq!(dev.close(&mut file), 0);
        assert!(file.handle.is_none());
        assert_eq!(file.negotiated_version[0], 0);
        assert_eq!(file.negotiated_version_len, 0);

        let mut reopened = make_file(Some(dev.open_handle().expect("reopen freed slot")));
        assert_eq!(dev.close(&mut reopened), 0);
        for mut other in others {
            assert_eq!(dev.close(&mut other), 0);
        }
    }
}

