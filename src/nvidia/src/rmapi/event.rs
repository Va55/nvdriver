//! Events: the OS event escapes `NV_ESC_ALLOC_OS_EVENT` (0xce) and `NV_ESC_FREE_OS_EVENT`
//! (0xcf) and the event class `NV01_EVENT_OS_EVENT` (0x79; 0x05 names it through
//! `hClass`).
//!
//! Original: `rm_ioctl` handles the two escapes in front of `RmIoctl`
//! (`allocate_os_event`, `free_os_event`, `free_os_events` of the public `osapi.c`); the
//! class is `_nv026867rm` `eventConstruct_IMPL` behind the parameter fixup
//! `rmapiFixupAllocParams`. Requirements section 5 has the evidence per rule.
//!
//! All eleven events of the CUDA workload are dataless and none of them had to fire for
//! the workload to finish. Events are registered and released here; nothing posts one, so
//! `poll` on a file never reports readiness.
//!
//! Declared deviation: the original replaces the `data` field of the class parameters (the
//! caller's descriptor number) by the kernel address of its event record and returns it to
//! userspace. Here the reply is an opaque non-zero cookie (the serial number of the OS
//! event record).
use crate::rmapi::slab::{DefaultAlloc, RmAlloc, Slab};
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

pub const ESC_ALLOC_OS_EVENT: u32 = 0xce;
pub const ESC_FREE_OS_EVENT: u32 = 0xcf;
/// `nv_ioctl_alloc_os_event_t` and `nv_ioctl_free_os_event_t`: hClient, hDevice, fd,
/// Status.
pub const ESCAPE_BYTES: usize = 16;

pub const CLASS_EVENT: u32 = 0x05;
pub const CLASS_KERNEL_CALLBACK: u32 = 0x78;
pub const CLASS_OS_EVENT: u32 = 0x79;
pub const CLASS_KERNEL_CALLBACK_EX: u32 = 0x7e;
/// NVOC class id of `Event`.
pub const EVENT_CLASS_ID: u32 = 0xa4_ecfc;
/// `NV0005_ALLOC_PARAMETERS`: hParentClient, hSrcResource, hClass, notifyIndex, data.
pub const PARAMS: usize = 24;

pub const NOTIFY_INDEX_MASK: u32 = 0xffff;
pub const FLAG_CLIENT_RM: u32 = 0x0400_0000;
pub const FLAG_NONSTALL_INTR: u32 = 0x0800_0000;
pub const FLAG_WITHOUT_EVENT_DATA: u32 = 0x1000_0000;
pub const FLAG_SUBDEVICE_SPECIFIC: u32 = 0x2000_0000;
pub const FLAG_BROADCAST: u32 = 0x8000_0000;

pub const OS_EVENTS: usize = 512;
pub const EVENTS: usize = 512;

/// One record of the open layer's event list (`nv_event_t`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OsEvent {
    /// `hParent`: the client handle of the request (not validated by the original).
    pub client: u32,
    /// The descriptor number the caller named (not checked against the calling file).
    pub fd: u32,
    /// The file the escape came through (`nvfp`).
    pub file: u64,
    /// Identity of this record; what a class 0x79 allocation returns in `data`.
    pub serial: u64,
}

/// What an event is registered on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Subdevice,
    /// A subdevice whose nonstall dispatcher posts only OS event records.
    SubdeviceOsNonstall,
    /// Another object that implements `INotifier` (a channel, an engine object).
    Notifier,
}

/// One registered event (`EVENTNOTIFICATION` in the source object's list).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub client: u32,
    pub handle: u32,
    /// Event class (`0x79` OS event, `0x78` kernel callback, `0x7e` kernel callback ex).
    pub class: u32,
    /// `hSrcResource`.
    pub source: u32,
    pub notify_index: u32,
    /// The OS event record the event posts to (`0` for kernel callback events).
    pub record: u64,
    /// Kernel callback function pointer (`0x78`: `data`, `0x7e`: `NVOS10_EVENT_KERNEL_CALLBACK_EX.func`).
    pub callback_fn: u64,
    /// Kernel callback opaque arg (`0x7e`: `NVOS10_EVENT_KERNEL_CALLBACK_EX.arg`).
    pub callback_arg: u64,
    /// With `NONSTALL_INTR`: the event is also on the non-stall list of an engine.
    pub nonstall: bool,
    /// GPU id of `source`, cached at event construction so IRQ dispatch never scans `GpuClasses`.
    pub gpu_id: u32,
    /// A HOST engine trigger could not queue this event's kernel callback (`SEMSURF_KCB` full):
    /// the deferred event pass queues it later. One mark per listener, so repeated triggers coalesce.
    pub host_trigger_pending: bool,
}

pub struct Table<A: RmAlloc = DefaultAlloc> {
    pub os: Slab<OsEvent, 0, A>,
    pub events: Slab<Event, 0, A>,
    serial: u64,
    pub generation: u64,
}

impl<A: RmAlloc> Default for Table<A> {
    fn default() -> Self {
        Self::new()
    }
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    crate::le::idx::u32(bytes, offset)
}
fn put(bytes: &mut [u8], offset: usize, value: u32) {
    crate::le::idx::put_u32(bytes, offset, value);
}

/// `NV2080_NOTIFIERS_FIFO_EVENT_MTHD` (`cl2080_notification.h`): the FIFO method event.
/// `eventGetEngineTypeFromSubNotifyIndex` maps it to `RM_ENGINE_TYPE_HOST`, so its
/// listeners are on the HOST engine's non-stall list.
pub const FIFO_EVENT_MTHD: u32 = 35;

/// `eventGetEngineTypeFromSubNotifyIndex`: whether a subdevice notifier index names an
/// engine (the non-stall list of that engine receives the event). The indexes are those
/// of `cl2080_notification.h`: FIFO method event, the copy engines, the graphics engines,
/// and the video and security engines.
pub fn nonstall_engine_exists(index: u32) -> bool {
    matches!(
        index,
        // GR0, PPP, NVDEC0..7, PDEC, CE0..9
        12..=32
        // FIFO_EVENT_MTHD
        | FIFO_EVENT_MTHD
        // NVENC0..2
        | 38..=40
        // SEC2
        | 115
        // NVJPEG0..7
        | 126..=133
        // GR1..7, OFA0
        | 146..=153
        // CE10..19
        | 166..=175
        // OFA1
        | 180
        // NVENC3
        | 183
    )
}

/// Whether `e` is a listener of `gpu`'s HOST engine non-stall list, as
/// `_gpuEngineEventNotificationListNotify` (`event_notification.c:279-443`) selects it for
/// `engineNonStallIntrNotifyEvent(pGpu, RM_ENGINE_TYPE_HOST, hEvent)` (what
/// `subdeviceCtrlCmdEventSetTriggerFifo_IMPL`, `subdevice_ctrl_event_kernel.c:65-75`,
/// calls): registered with the non-stall flag for index [`FIFO_EVENT_MTHD`] on `gpu`, and
/// `h_event` is zero or the event's own handle. Stock compares the handle alone; the
/// client that owns it is not part of the match.
pub fn host_engine_listener(e: &Event, gpu: u32, h_event: u32) -> bool {
    e.nonstall
        && e.gpu_id == gpu
        && (e.notify_index & NOTIFY_INDEX_MASK) == FIFO_EVENT_MTHD
        && (h_event == 0 || e.handle == h_event)
}

/// The parameter fixup every Event-class allocation gets before the resource server
/// looks at it (`rmapiFixupAllocParams`). `class` is the class of the request and
/// `parent` its parent; both may change. `is_event` says whether a class resolves to the
/// Event class.
pub fn fixup(
    root: u32,
    parent: &mut u32,
    class: &mut u32,
    params: &mut [u8],
    is_event: &dyn Fn(u32) -> bool,
) -> NvStatus {
    if params.len() < PARAMS {
        return status::OK;
    }
    if *class == CLASS_EVENT {
        *class = word(params, 8);
    }
    put(params, 4, *parent);
    // No event under another client than its source: the object goes under the client.
    if word(params, 0) != root {
        *parent = root;
    }
    if is_event(*class) {
        status::OK
    } else {
        status::INVALID_CLASS
    }
}

pub struct Request<'a> {
    pub client: u32,
    pub handle: u32,
    pub class: u32,
    pub kernel: bool,
    /// Decoded `(func, arg)` for `CLASS_KERNEL_CALLBACK_EX` (`0x7e`) when `kernel == true`.
    pub kernel_cb_ex: Option<(u64, u64)>,
    pub params: &'a mut [u8],
}

impl<A: RmAlloc> Table<A> {
    pub const fn new() -> Self {
        Self {
            os: Slab::new(),
            events: Slab::new(),
            serial: 0,
            generation: 0,
        }
    }

    pub(super) fn record(&self, client: u32, fd: u32) -> Option<OsEvent> {
        self.os
            .iter()
            .flatten()
            .find(|record| record.client == client && record.fd == fd)
            .copied()
    }

    pub fn record_by_serial(&self, client: u32, serial: u64) -> Option<&OsEvent> {
        self.os
            .iter()
            .flatten()
            .find(|record| record.client == client && record.serial == serial)
    }
    pub fn os_event_count(&self) -> usize {
        self.os.iter().flatten().count()
    }
    pub fn event_count(&self) -> usize {
        self.events.iter().flatten().count()
    }
    pub fn event(&self, client: u32, handle: u32) -> Option<Event> {
        self.events
            .iter()
            .flatten()
            .find(|event| event.client == client && event.handle == handle)
            .copied()
    }

    /// `NV_ESC_ALLOC_OS_EVENT`. `Err` is the escape's own failure (wrong size: the ioctl
    /// fails and the block is not touched); otherwise the status field holds the result.
    pub fn alloc_os_event(&mut self, file: u64, top: &mut [u8]) -> Result<(), NvStatus> {
        if top.len() != ESCAPE_BYTES {
            return Err(status::INVALID_ARGUMENT);
        }
        let (client, fd) = (word(top, 0), word(top, 8));
        // Only one event per (client, descriptor); that and an allocation failure are
        // both reported as INSUFFICIENT_RESOURCES.
        let result = if self.record(client, fd).is_some() {
            status::INSUFFICIENT_RESOURCES
        } else {
            let mut serial = self.serial;
            loop {
                serial = serial.wrapping_add(1);
                if serial == 0 {
                    serial = 1;
                }
                if !self.os.iter().flatten().any(|r| r.serial == serial) {
                    break;
                }
            }
            if let Some(slot) = self.os.ensure_slot() {
                self.serial = serial;
                self.generation = self.generation.wrapping_add(1);
                *slot = Some(OsEvent {
                    client,
                    fd,
                    file,
                    serial,
                });
                status::OK
            } else {
                status::INSUFFICIENT_RESOURCES
            }
        };
        put(top, 12, result.0);
        Ok(())
    }

    /// `NV_ESC_FREE_OS_EVENT`: the record of (client, descriptor) leaves the list. Events
    /// that reference it keep their registration (the original defers the release of the
    /// record until they are gone).
    pub fn free_os_event(
        &mut self,
        file: u64,
        admin: bool,
        top: &mut [u8],
    ) -> Result<(), NvStatus> {
        if top.len() != ESCAPE_BYTES {
            return Err(status::INVALID_ARGUMENT);
        }
        let (client, fd) = (word(top, 0), word(top, 8));
        let idx = self.os.iter().position(|slot| {
            slot.is_some_and(|record| {
                record.client == client && record.fd == fd && (admin || record.file == file)
            })
        });
        let result = match idx {
            Some(i) => {
                let _ = self.os.clear_slot(i);
                self.generation = self.generation.wrapping_add(1);
                status::OK
            }
            None => status::INVALID_EVENT,
        };
        put(top, 12, result.0);
        Ok(())
    }

    pub(super) fn purge_os_events(&mut self, mut matches: impl FnMut(OsEvent) -> bool) -> usize {
        let mut purged = 0;
        for idx in 0..self.os.len() {
            if self.os[idx].is_some_and(&mut matches) {
                let _ = self.os.clear_slot(idx);
                purged += 1;
            }
        }
        if purged != 0 {
            self.generation = self.generation.wrapping_add(1);
        }
        purged
    }

    /// `rm_client_free_os_events`: a root client was freed.
    pub fn purge_client(&mut self, client: u32) -> usize {
        self.purge_os_events(|record| record.client == client)
    }

    /// `free_os_events(nvfp, 0)` of `rm_cleanup_file_private`: a file was closed. The
    /// original's test also matches records whose client handle is 0.
    pub fn purge_file(&mut self, file: u64) -> usize {
        self.purge_os_events(|record| record.file == file || record.client == 0)
    }

    /// The Event constructor (`eventConstruct_IMPL`, 580.178.04), after [`fixup`].
    /// `source` says what `hSrcResource` of the client is: `None` when it does not exist
    /// or does not implement `INotifier`.
    pub fn construct(
        &mut self,
        request: &mut Request,
        source: &dyn Fn(u32) -> Option<(Source, u32)>,
    ) -> NvStatus {
        let params = &mut *request.params;
        if params.len() < PARAMS {
            return status::INVALID_ARGUMENT;
        }
        match request.class {
            CLASS_OS_EVENT => {}
            // Kernel callbacks require RS_PRIV_LEVEL_KERNEL (`eventConstruct_IMPL` 0x326ef3).
            CLASS_KERNEL_CALLBACK | CLASS_KERNEL_CALLBACK_EX => {
                if !request.kernel {
                    return status::ILLEGAL_ACTION;
                }
            }
            _ => return status::INVALID_CLASS,
        }
        let (notifier_client, source_handle, notify_index) =
            (word(params, 0), word(params, 4), word(params, 12));
        if notifier_client != 0 && notifier_client != request.client {
            // A source under another client (serverGetClientUnderLock): not implemented.
            return status::NOT_SUPPORTED;
        }
        // eventInit.
        let Some((kind, gpu_id)) = source(source_handle) else {
            return status::INVALID_OBJECT;
        };
        let (record_serial, callback_fn, callback_arg) = match request.class {
            CLASS_OS_EVENT => {
                // osUserHandleToKernelPtr: the descriptor names an OS event record of the client.
                let fd = crate::le::idx::u64(params, 16);
                let Some(record) = u32::try_from(fd)
                    .ok()
                    .and_then(|fd| self.record(request.client, fd))
                else {
                    return status::OBJECT_NOT_FOUND;
                };
                (record.serial, 0, 0)
            }
            CLASS_KERNEL_CALLBACK => {
                let func = crate::le::idx::u64(params, 16);
                if func == 0 {
                    return status::INVALID_ARGUMENT;
                }
                (0, func, 0)
            }
            CLASS_KERNEL_CALLBACK_EX => {
                let Some((func, arg)) = request.kernel_cb_ex else {
                    return status::INVALID_ARGUMENT;
                };
                if func == 0 {
                    return status::INVALID_ARGUMENT;
                }
                (0, func, arg)
            }
            _ => return status::INVALID_CLASS,
        };
        // registerEventNotification.
        let nonstall = notify_index & FLAG_NONSTALL_INTR != 0;
        if nonstall {
            let index = notify_index & NOTIFY_INDEX_MASK;
            // stock divergence SD-239: OS-event-only nonstall dispatch on GP104.
            let supported = match kind {
                Source::Notifier => return status::INVALID_ARGUMENT,
                Source::SubdeviceOsNonstall => {
                    callback_fn == 0 && crate::gpu::gp104_nonstall::event_slot(index).is_some()
                }
                Source::Subdevice => nonstall_engine_exists(index),
            };
            if !supported {
                return status::NOT_SUPPORTED;
            }
        }
        let Some(slot) = self.events.ensure_slot() else {
            return status::INSUFFICIENT_RESOURCES;
        };
        if request.class == CLASS_OS_EVENT {
            crate::le::idx::put_u64(params, 16, record_serial);
        }
        *slot = Some(Event {
            client: request.client,
            handle: request.handle,
            class: request.class,
            source: source_handle,
            notify_index,
            record: record_serial,
            callback_fn,
            callback_arg,
            nonstall,
            gpu_id,
            host_trigger_pending: false,
        });
        self.generation = self.generation.wrapping_add(1);
        status::OK
    }

    /// `eventDestruct_IMPL` and `CliDelObjectEvents`: the first registration at slot `from`
    /// or later that is the event `handle`, or is on the freed object `handle`, leaves its
    /// list. Returns its slot: a drain resumes after it.
    pub fn release(&mut self, client: u32, handle: u32, from: usize) -> Option<(usize, Event)> {
        let idx = from
            + self.events.iter().skip(from).position(|slot| {
                slot.is_some_and(|event| {
                    event.client == client && (event.handle == handle || event.source == handle)
                })
            })?;
        let removed = self.events.clear_slot(idx)?;
        self.generation = self.generation.wrapping_add(1);
        Some((idx, removed))
    }

    /// Clears the HOST engine trigger marks of `gpu_id`'s events: the GPU is gone
    /// (`GpuClasses::remove_gpu_except`), so no deferred pass may call their callbacks.
    pub fn clear_host_trigger_marks(&mut self, gpu_id: u32) {
        for e in self.events.iter_mut().flatten() {
            if e.gpu_id == gpu_id {
                e.host_trigger_pending = false;
            }
        }
    }
}

/// Returns whether an RMAPI escape (and, for `RM_CONTROL` / `RM_VID_HEAP_CONTROL`, its command
/// or function word at `top[8..12]`, such as `NVOS32` free functions `3`/`20`, plus
/// `RM_ALLOC_OBJECT`, `RM_ALLOC`, `RM_FREE`, and OS event escapes) can mutate non-stall event
/// registrations, non-stall action masks, or async SEMSURF/MemMapper waiters tracked in the C
/// hardirq fast-post snapshot.
pub fn fast_nonstall_may_mutate(escape: u32, top: &[u8]) -> bool {
    matches!(
        escape,
        crate::rmapi::escape::RM_ALLOC_OBJECT
            | crate::rmapi::escape::RM_FREE
            | crate::rmapi::escape::RM_ALLOC
            | ESC_ALLOC_OS_EVENT
            | ESC_FREE_OS_EVENT
    ) || matches!(
        crate::le::get::u32(top, 8),
        Some(word8)
            if (escape == crate::rmapi::escape::RM_CONTROL
                && (matches!(word8, 0x2080_0301 | 0x00da_0001..=0x00da_0006)
                    || (word8 >> 16) == 0x00fe))
                || (escape == crate::rmapi::escape::RM_VID_HEAP_CONTROL
                    && matches!(word8, 3 | 20))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_os_event_serial_wraps_safely_skipping_zero_and_active() {
        let mut table = Table::<DefaultAlloc>::new();
        let mut top1 = [0u8; ESCAPE_BYTES];
        put(&mut top1, 0, 0xc1d0_0001);
        put(&mut top1, 8, 10);
        table.alloc_os_event(1, &mut top1).unwrap();
        assert_eq!(word(&top1, 12), status::OK.0);
        let first_serial = table.record(0xc1d0_0001, 10).unwrap().serial;
        assert_eq!(first_serial, 1);

        // Simulate u64::MAX wrap: must skip 0 and active serial 1, picking 2.
        table.serial = u64::MAX;
        let mut top2 = [0u8; ESCAPE_BYTES];
        put(&mut top2, 0, 0xc1d0_0001);
        put(&mut top2, 8, 11);
        table.alloc_os_event(1, &mut top2).unwrap();
        assert_eq!(word(&top2, 12), status::OK.0);
        assert_eq!(table.record(0xc1d0_0001, 11).unwrap().serial, 2);
    }

    /// `release` scans from `from`: earlier slots are left alone and later matches are
    /// found, in adjacent slots and in the last one.
    #[test]
    fn release_resumes_at_the_given_slot() {
        let mut table = Table::<DefaultAlloc>::new();
        for (handle, source) in [(0xe0, 0x50), (0xe1, 0x50), (0xe2, 0x51), (0xe3, 0x50)] {
            *table.events.ensure_slot().unwrap() = Some(Event {
                client: 1,
                handle,
                class: CLASS_OS_EVENT,
                source,
                notify_index: 0,
                record: 1,
                callback_fn: 0,
                callback_arg: 0,
                nonstall: false,
                gpu_id: 0,
                host_trigger_pending: false,
            });
        }
        let mut release = |from| {
            let (idx, event) = table.release(1, 0x50, from)?;
            Some((idx, event.handle))
        };
        assert_eq!(release(1), Some((1, 0xe1)));
        assert_eq!(release(2), Some((3, 0xe3)));
        assert_eq!(release(4), None);
        assert_eq!(release(0), Some((0, 0xe0)));
        assert_eq!(release(1), None);
        assert_eq!(table.events.count(), 1);
    }

    #[test]
    fn fast_nonstall_may_mutate_matches_event_action_and_async_escapes() {
        assert!(fast_nonstall_may_mutate(0x28, &[]));
        assert!(fast_nonstall_may_mutate(0x29, &[]));
        assert!(fast_nonstall_may_mutate(0x2b, &[]));
        assert!(fast_nonstall_may_mutate(ESC_ALLOC_OS_EVENT, &[]));
        assert!(fast_nonstall_may_mutate(ESC_FREE_OS_EVENT, &[]));

        let ctrl_top = |cmd: u32| {
            let mut top = [0u8; 32];
            top[8..12].copy_from_slice(&cmd.to_le_bytes());
            top
        };
        assert!(!fast_nonstall_may_mutate(0x2a, &[0u8; 11]));
        assert!(fast_nonstall_may_mutate(0x2a, &ctrl_top(0x2080_0301)));
        for cmd in 0x00da_0001..=0x00da_0006 {
            assert!(fast_nonstall_may_mutate(0x2a, &ctrl_top(cmd)), "{cmd:#x}");
        }
        assert!(fast_nonstall_may_mutate(0x2a, &ctrl_top(0x00fe_0000)));
        assert!(fast_nonstall_may_mutate(0x2a, &ctrl_top(0x00fe_ffff)));
        assert!(!fast_nonstall_may_mutate(0x2a, &ctrl_top(0x2080_0308)));
        assert!(!fast_nonstall_may_mutate(0x2a, &ctrl_top(0x00da_0000)));
        assert!(!fast_nonstall_may_mutate(0x2a, &ctrl_top(0x00da_0007)));
        assert!(!fast_nonstall_may_mutate(0x2a, &ctrl_top(0x00fd_0001)));
        assert!(!fast_nonstall_may_mutate(0x2a, &ctrl_top(0x00ff_0001)));

        assert!(!fast_nonstall_may_mutate(0x4a, &[0u8; 11]));
        assert!(fast_nonstall_may_mutate(0x4a, &ctrl_top(3)));
        assert!(fast_nonstall_may_mutate(0x4a, &ctrl_top(20)));
        assert!(!fast_nonstall_may_mutate(0x4a, &ctrl_top(2)));
        assert!(!fast_nonstall_may_mutate(0x4a, &ctrl_top(5)));

        for esc in [0x27, 0x34, 0x35, 0x4a, 0x4e, 0x4f, 0x54, 0x57, 0x58, 0x59] {
            assert!(!fast_nonstall_may_mutate(esc, &[0u8; 32]), "{esc:#x}");
        }
    }

    /// `_gpuEngineEventNotificationListNotify` (`event_notification.c:305-307`): the HOST
    /// list holds non-stall index-35 events of this GPU; `hEvent` 0 matches all of them,
    /// any other value only the event whose handle it is - the client is not compared.
    #[test]
    fn host_engine_listener_selects_by_gpu_index_and_handle_only() {
        let listener = |client: u32,
                        handle: u32,
                        source: u32,
                        notify_index: u32,
                        nonstall: bool,
                        gpu_id: u32| Event {
            client,
            handle,
            class: CLASS_OS_EVENT,
            source,
            notify_index,
            record: 1,
            callback_fn: 0,
            callback_arg: 0,
            nonstall,
            gpu_id,
            host_trigger_pending: false,
        };
        let nonstall_fifo = FLAG_NONSTALL_INTR | FIFO_EVENT_MTHD;
        let a = listener(
            0xc1d0_0001,
            0x6000_0001,
            0xceef_0000,
            nonstall_fifo,
            true,
            1,
        );
        let b = listener(
            0xc1d0_0002,
            0x6000_0002,
            0xceef_0001,
            nonstall_fifo,
            true,
            1,
        );
        // another GPU, another index, or index 35 without the non-stall flag: not on the list
        assert!(!host_engine_listener(
            &listener(
                0xc1d0_0001,
                0x6000_0003,
                0xceef_0002,
                nonstall_fifo,
                true,
                2
            ),
            1,
            0
        ));
        assert!(!host_engine_listener(
            &listener(
                0xc1d0_0001,
                0x6000_0004,
                0xceef_0000,
                FLAG_NONSTALL_INTR | 34,
                true,
                1
            ),
            1,
            0
        ));
        assert!(!host_engine_listener(
            &listener(
                0xc1d0_0001,
                0x6000_0005,
                0xceef_0000,
                FIFO_EVENT_MTHD,
                false,
                1
            ),
            1,
            0
        ));

        // hEvent 0: every listener of the GPU's list
        assert!(host_engine_listener(&a, 1, 0));
        assert!(host_engine_listener(&b, 1, 0));
        // a specific handle: that event, whichever client holds it
        assert!(host_engine_listener(&a, 1, 0x6000_0001));
        assert!(!host_engine_listener(&b, 1, 0x6000_0001));
        assert!(!host_engine_listener(&a, 1, 0x6000_ffff));
        // the flags above the index do not matter to the match
        assert!(host_engine_listener(&a, 1, 0x6000_0001));
    }

    #[test]
    fn record_by_serial_and_purge_os_events_match_and_bump_generation() {
        let mut table: Table = Table::new();
        let mut req = [0u8; ESCAPE_BYTES];
        put(&mut req, 0, 0xc1d0_0001);
        put(&mut req, 8, 7);
        assert_eq!(table.alloc_os_event(0x100, &mut req), Ok(()));
        assert_eq!(word(&req, 12), status::OK.0);
        let rec = table.record(0xc1d0_0001, 7).expect("allocated os event");
        assert_eq!(table.record_by_serial(0xc1d0_0001, rec.serial), Some(&rec));
        assert_eq!(table.record_by_serial(0xc1d0_0002, rec.serial), None);
        assert_eq!(table.record_by_serial(0xc1d0_0001, rec.serial + 1), None);

        let gen_before = table.generation;
        assert_eq!(table.purge_os_events(|r| r.fd == 99), 0);
        assert_eq!(table.generation, gen_before);
        assert_eq!(table.purge_os_events(|r| r.serial == rec.serial), 1);
        assert_eq!(table.generation, gen_before + 1);
        assert_eq!(table.record_by_serial(0xc1d0_0001, rec.serial), None);
    }

    #[test]
    fn os_only_nonstall_source_rejects_kernel_callbacks_and_unrouted_engines() {
        let mut table = Table::<DefaultAlloc>::new();
        let mut record = [0u8; ESCAPE_BYTES];
        put(&mut record, 0, 1);
        put(&mut record, 8, 10);
        table.alloc_os_event(1, &mut record).unwrap();
        for (i, (source, class, notify, data, expected)) in [
            (
                Source::SubdeviceOsNonstall,
                CLASS_KERNEL_CALLBACK,
                FLAG_NONSTALL_INTR | 23,
                1u64,
                status::NOT_SUPPORTED,
            ),
            (
                Source::SubdeviceOsNonstall,
                CLASS_KERNEL_CALLBACK_EX,
                FLAG_NONSTALL_INTR | 23,
                1,
                status::NOT_SUPPORTED,
            ),
            (
                Source::SubdeviceOsNonstall,
                CLASS_OS_EVENT,
                FLAG_NONSTALL_INTR | 27,
                10,
                status::NOT_SUPPORTED,
            ),
            (
                Source::Notifier,
                CLASS_OS_EVENT,
                FLAG_NONSTALL_INTR | 23,
                10,
                status::INVALID_ARGUMENT,
            ),
            (
                Source::Subdevice,
                CLASS_OS_EVENT,
                FLAG_NONSTALL_INTR | 27,
                10,
                status::OK,
            ),
            (
                Source::SubdeviceOsNonstall,
                CLASS_OS_EVENT,
                FLAG_NONSTALL_INTR | 23,
                10,
                status::OK,
            ),
            (
                Source::SubdeviceOsNonstall,
                CLASS_KERNEL_CALLBACK_EX,
                23,
                1,
                status::OK,
            ),
            (
                Source::Subdevice,
                CLASS_KERNEL_CALLBACK,
                FLAG_NONSTALL_INTR | 23,
                1,
                status::OK,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let mut params = [0u8; PARAMS];
            put(&mut params, 4, 2);
            put(&mut params, 12, notify);
            crate::le::idx::put_u64(&mut params, 16, data);
            let handle = 100 + i as u32;
            let got = table.construct(
                &mut Request {
                    client: 1,
                    handle,
                    class,
                    kernel: true,
                    kernel_cb_ex: Some((1, 2)),
                    params: &mut params,
                },
                &|_| Some((source, 0)),
            );
            assert_eq!(got, expected, "case {i}");
            assert_eq!(table.event(1, handle).is_some(), expected == status::OK);
            if expected != status::OK {
                assert_eq!(crate::le::idx::u64(&params, 16), data, "case {i}");
            }
        }
    }
}
