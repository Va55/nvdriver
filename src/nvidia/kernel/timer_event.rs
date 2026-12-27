//! Closed580 OS events: jiffy IRQ enqueues work; an ordinary worker enters
//! actual RM thread/GPU-group-device ownership before list service/callback.
//! No initialized timer graph, list, locking or hardware readiness is inferred.
use crate::{
    gpu::GpuLease,
    nano_timer::{self, NanoTimer},
};
use core::{
    ffi::c_void,
    marker::PhantomData,
    mem::ManuallyDrop,
    ptr::{self, NonNull},
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering},
};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{
    bringup::ExecutedStatus,
    timer::load::{self, OsRelative},
};
const INVALID: NvStatus = NvStatus(0x40);
const QUEUED: u32 = 4;
static NEXT_SOURCE: AtomicU64 = AtomicU64::new(1);
unsafe extern "C" {
    fn nv_rs_clock_store_process_context() -> bool;
    fn nv_rs_event_work_create(
        callback: unsafe extern "C" fn(*mut c_void),
        payload: *mut c_void,
        out: *mut *mut c_void,
    ) -> i32;
    fn nv_rs_event_work_enqueue(work: *mut c_void) -> i32;
    fn nv_rs_event_work_close(work: *mut c_void) -> i32;
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Queue,
    Enter,
    Service,
}
pub enum WorkEnter<G> {
    Acquired(G),
    Rejected(ExecutedStatus),
}

/// # Safety
/// For RM service, the queued worker enters its ACTUAL ordinary thread-state entry and GPU-group
/// DEVICE lock (original work flags0x1003), held by Guard through service/invoke.
/// remove_from_active_list checks actual timer24a OR eventflags8, actual OS258
/// membership, unlinks the node and clears inuse30. Return executedOK only for
/// a real eligible non-null callback; original3f means no invoke/no bit4clear.
/// Missing callback diagnostics belong to the real provider. No absent provider
/// may synthesize success, an empty list, a current thread or an acquired lock.
/// invoke executes the actual callback in WORKER context; no self/same-domain
/// synchronous event close is permitted. Separately queued work owns its refs.
/// detach runs in process context, prevents future dispatch and removes all
/// external event references under actual serialization. It is retryable and
/// returns with no callback-required locks held across cancellation/work join.
/// diagnostic must be IRQ-safe for Queue and execute actual diagnostic policy.
/// An OS-only test callback models only its own one-event context, not RM readiness.
pub unsafe trait Dispatch: Sync + 'static {
    type Guard<'a>
    where
        Self: 'a;
    fn enter_work(&self) -> Result<WorkEnter<Self::Guard<'_>>, NvStatus>;
    fn remove_from_active_list(
        &self,
        guard: &mut Self::Guard<'_>,
        event: &Fields,
    ) -> Result<ExecutedStatus, NvStatus>;
    fn invoke(&self, guard: &mut Self::Guard<'_>, event: &Fields);
    fn detach(&self) -> Result<(), NvStatus>;
    fn diagnostic(&self, stage: Stage, status: NvStatus);
}
pub trait Diagnostics {
    fn event_diagnostic(&mut self, event: load::Diagnostic) -> Result<(), NvStatus>;
}
pub struct Source {
    gpu: GpuLease,
    id: u64,
}
impl Source {
    pub fn new(gpu: GpuLease) -> Result<Self, (i32, GpuLease)> {
        if let Err(e) = gpu.identity() {
            return Err((e, gpu));
        }
        let id = match NEXT_SOURCE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
        {
            Ok(v) => v,
            Err(_) => return Err((-75, gpu)),
        };
        Ok(Self { gpu, id })
    }
    /// Software OS-event registration only; closed580's observed jiffy selection.
    /// Missing work registration returns the entire partially constructed event.
    pub fn create<C: Dispatch>(
        &self,
        flags: u32,
        period_ns: u64,
        dispatch: C,
    ) -> Result<Event<C>, CreateFailure<C>> {
        let gpu = match self.gpu.try_clone() {
            Ok(g) => g,
            Err(e) => {
                return Err(CreateFailure {
                    error: Error::Os(e),
                    dispatch: Some(dispatch),
                    gpu: None,
                    retained: None,
                })
            }
        };
        let callback = CallbackState {
            fields: Fields {
                flags: AtomicU32::new(flags),
                period_ns: AtomicU64::new(period_ns),
                started_ns: AtomicU64::new(0),
            },
            failure: AtomicU64::new(0),
            executed: AtomicU64::new(0),
            queue_status: AtomicU64::new(0),
            closing: AtomicBool::new(false),
            work: AtomicPtr::new(ptr::null_mut()),
            dispatch,
        };
        // SAFETY: `gpu` is a live cloned `GpuLease` from `self`, `CallbackState<C>` satisfies
        // `nano_timer::Callback` via `C: Dispatch`'s unsafe contract, and `Event::close`/`Drop`
        // synchronously stops and joins the timer (or retains the owner on invalid-context Drop).
        let timer = match unsafe { NanoTimer::create_jiffy(gpu, callback) } {
            Ok(t) => t,
            Err(f) => {
                let nano_timer::CreateFailure {
                    error,
                    callback,
                    gpu,
                } = f;
                return Err(CreateFailure {
                    error: Error::Os(error),
                    dispatch: Some(callback.dispatch),
                    gpu: Some(gpu),
                    retained: None,
                });
            }
        };
        let mut event = Event {
            source: self.id,
            timer: Some(ManuallyDrop::new(timer)),
            work: None,
        };
        let result = (|| {
            let state = event
                .timer
                .as_ref()
                .ok_or(Error::State)?
                .callback()
                .map_err(Error::Os)?;
            let mut raw = ptr::null_mut();
            // SAFETY: `state` points to the heap-allocated `CallbackState<C>` inside
            // `event.timer`, which outlives `event.work` because `Event::close` cancels the
            // timer and flushes/closes `event.work` before closing `event.timer`; `&mut raw`
            // is a valid aligned out-pointer.
            let code = unsafe {
                nv_rs_event_work_create(
                    deferred::<C>,
                    (state as *const CallbackState<C>).cast_mut().cast(),
                    &mut raw,
                )
            };
            if let Some(work) = NonNull::new(raw) {
                event.work = Some(work);
                state.work.store(raw, Ordering::Release);
            }
            if code != 0 {
                return Err(Error::Os(code));
            }
            if event.work.is_none() {
                return Err(Error::Os(-5));
            }
            Ok(())
        })();
        match result {
            Ok(()) => Ok(event),
            Err(error) => Err(CreateFailure {
                error,
                dispatch: None,
                gpu: None,
                retained: Some(event),
            }),
        }
    }
}
pub struct Fields {
    flags: AtomicU32,
    period_ns: AtomicU64,
    started_ns: AtomicU64,
}
impl Fields {
    pub fn flags(&self) -> u32 {
        self.flags.load(Ordering::Acquire)
    }
    pub fn set_flags(&self, v: u32) {
        self.flags.store(v, Ordering::Release);
    }
    pub fn period_ns(&self) -> u64 {
        self.period_ns.load(Ordering::Acquire)
    }
    pub fn set_period_ns(&self, v: u64) {
        self.period_ns.store(v, Ordering::Release);
    }
    pub fn started_ns(&self) -> u64 {
        self.started_ns.load(Ordering::Acquire)
    }
    pub fn set_started_ns(&self, v: u64) {
        self.started_ns.store(v, Ordering::Release);
    }
}
struct CallbackState<C: Dispatch> {
    fields: Fields,
    failure: AtomicU64,
    executed: AtomicU64,
    queue_status: AtomicU64,
    closing: AtomicBool,
    work: AtomicPtr<c_void>,
    dispatch: C,
}
impl<C: Dispatch> CallbackState<C> {
    fn unavailable(&self, stage: Stage, status: NvStatus) {
        self.failure
            .store((1u64 << 32) | u64::from(status.0), Ordering::Release);
        self.dispatch.diagnostic(stage, status);
    }
    fn service(&self) {
        if self.failure.load(Ordering::Acquire) != 0 {
            return;
        }
        let mut guard = match self.dispatch.enter_work() {
            Ok(WorkEnter::Acquired(g)) => g,
            Ok(WorkEnter::Rejected(status)) => {
                if status.status() == NvStatus::OK {
                    self.unavailable(Stage::Enter, INVALID);
                    return;
                }
                self.executed.store(
                    (1u64 << 32) | u64::from(status.status().0),
                    Ordering::Release,
                );
                return;
            }
            Err(e) => {
                self.unavailable(Stage::Enter, e);
                return;
            }
        };
        let receipt = match self
            .dispatch
            .remove_from_active_list(&mut guard, &self.fields)
        {
            Ok(v) => v,
            Err(e) => {
                self.unavailable(Stage::Service, e);
                return;
            }
        };
        if receipt.status() == NvStatus::OK {
            self.dispatch.invoke(&mut guard, &self.fields);
            // Only AFTER the real deferred callback, never in IRQ or after enqueue.
            self.fields.flags.fetch_and(!QUEUED, Ordering::AcqRel);
        }
        self.executed.store(
            (1u64 << 32) | u64::from(receipt.status().0),
            Ordering::Release,
        );
    }
}
unsafe extern "C" fn deferred<C: Dispatch>(raw: *mut c_void) {
    // SAFETY: `nv_rs_event_work_create` registers `deferred::<C>` only with the live
    // `CallbackState<C>` owned inside `Event`'s `NanoTimer` payload, and `Event::close` calls
    // `nv_rs_event_work_close` (flushing the workqueue) before destroying `timer`.
    unsafe {
        (&*raw.cast::<CallbackState<C>>()).service();
    }
}
unsafe impl<C: Dispatch> nano_timer::Callback for CallbackState<C> {
    fn fire(&self) {
        // Closing joins this IRQ producer before destroying/draining work storage.
        if self.closing.load(Ordering::Acquire) {
            return;
        }
        let work = self.work.load(Ordering::Acquire);
        if work.is_null() {
            self.unavailable(Stage::Queue, INVALID);
            return;
        }
        // SAFETY: `work` was loaded non-null with Acquire ordering from `self.work` and stays
        // valid because `Event::close` cancels and joins the timer before closing `work`.
        let code = unsafe { nv_rs_event_work_enqueue(work) };
        if code == 0 {
            self.queue_status.store(1u64 << 32, Ordering::Release);
        } else if code == -12 {
            // Actual work allocation failure is an executed original51, not an
            // unavailable service. Preserve the event/queued bit and allow retry.
            self.queue_status
                .store((1u64 << 32) | 0x51, Ordering::Release);
            self.dispatch.diagnostic(Stage::Queue, NvStatus(0x51));
        } else {
            self.unavailable(Stage::Queue, INVALID);
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Os(i32),
    Service(NvStatus),
    State,
    Context,
}
pub struct CreateFailure<C: Dispatch> {
    pub error: Error,
    pub dispatch: Option<C>,
    pub gpu: Option<GpuLease>,
    pub retained: Option<Event<C>>,
}
#[must_use = "unlink, cancel IRQ, and join deferred work before GPU/event teardown"]
pub struct Event<C: Dispatch> {
    source: u64,
    timer: Option<ManuallyDrop<NanoTimer<CallbackState<C>>>>,
    work: Option<NonNull<c_void>>,
}
pub struct EventRef<'a, C: Dispatch> {
    event: &'a Event<C>,
}
pub struct HandleRef<'a, C: Dispatch> {
    source: u64,
    timer: &'a NanoTimer<CallbackState<C>>,
}
impl<C: Dispatch> Event<C> {
    pub fn reference(&self) -> EventRef<'_, C> {
        EventRef { event: self }
    }
    fn state(&self) -> Result<&CallbackState<C>, Error> {
        self.timer
            .as_ref()
            .ok_or(Error::State)?
            .callback()
            .map_err(Error::Os)
    }
    pub fn fields(&self) -> Result<&Fields, Error> {
        Ok(&self.state()?.fields)
    }
    pub fn dispatch(&self) -> Result<&C, Error> {
        Ok(&self.state()?.dispatch)
    }
    pub fn flags(&self) -> Result<u32, Error> {
        Ok(self.fields()?.flags())
    }
    pub fn callback_failure(&self) -> Result<Option<NvStatus>, Error> {
        let v = self.state()?.failure.load(Ordering::Acquire);
        Ok((v != 0).then_some(NvStatus(v as u32)))
    }
    pub fn queue_status(&self) -> Result<Option<NvStatus>, Error> {
        let v = self.state()?.queue_status.load(Ordering::Acquire);
        Ok((v != 0).then_some(NvStatus(v as u32)))
    }
    pub fn service_status(&self) -> Result<Option<NvStatus>, Error> {
        let v = self.state()?.executed.load(Ordering::Acquire);
        Ok((v != 0).then_some(NvStatus(v as u32)))
    }
    pub fn close(&mut self) -> Result<(), Error> {
        let Some(timer) = self.timer.as_mut() else {
            return Ok(());
        };
        // SAFETY: `nv_rs_clock_store_process_context` is a read-only kernel context check
        // with no pointer arguments or preconditions.
        if !unsafe { nv_rs_clock_store_process_context() } {
            return Err(Error::Context);
        }
        timer
            .callback()
            .map_err(Error::Os)?
            .closing
            .store(true, Ordering::Release);
        timer
            .callback()
            .map_err(Error::Os)?
            .dispatch
            .detach()
            .map_err(Error::Service)?;
        // Stop/join IRQ before the independent work join. Joining only NanoTimer
        // would leave queued workers pointing into a freed callback payload.
        timer.cancel().map_err(Error::Os)?;
        if let Some(work) = self.work {
            // SAFETY: Process context was checked above, `timer.cancel()` joined any active
            // IRQ producer, `work` is the live handle from `nv_rs_event_work_create`, and
            // `self.work` is cleared immediately on `code == 0` so it is closed at most once.
            let code = unsafe { nv_rs_event_work_close(work.as_ptr()) };
            if code != 0 {
                return Err(Error::Os(code));
            }
            self.work = None;
            timer
                .callback()
                .map_err(Error::Os)?
                .work
                .store(ptr::null_mut(), Ordering::Release);
        }
        timer.close().map_err(Error::Os)?;
        if let Some(timer) = self.timer.take() {
            drop(ManuallyDrop::into_inner(timer));
        }
        Ok(())
    }
}
impl<C: Dispatch> Drop for Event<C> {
    fn drop(&mut self) {
        let _ = self.close(); /* Failed teardown retains both work and timer, all payloads and GPU pins. */
    }
}
pub struct Relative<'a, C: Dispatch, D: Diagnostics> {
    source: &'a Source,
    diagnostics: &'a mut D,
    event: PhantomData<C>,
}
impl<'a, C: Dispatch, D: Diagnostics> Relative<'a, C, D> {
    /// # Safety
    /// Hold actual timer/event/list synchronization for the entire helper; its
    /// deferred Dispatch must acquire/cooperate with that same owner lock.
    pub unsafe fn new(source: &'a Source, diagnostics: &'a mut D) -> Self {
        Self {
            source,
            diagnostics,
            event: PhantomData,
        }
    }
}
impl<'a, C: Dispatch, D: Diagnostics> OsRelative for Relative<'a, C, D> {
    type Event = EventRef<'a, C>;
    type Gpu = &'a GpuLease;
    type Handle = HandleRef<'a, C>;
    fn resolve_timer_gpu(&mut self) -> Result<Self::Gpu, NvStatus> {
        self.source.gpu.identity().map_err(|_| INVALID)?;
        Ok(&self.source.gpu)
    }
    fn os_handle(&mut self, event: &Self::Event) -> Result<Option<Self::Handle>, NvStatus> {
        if event.event.source != self.source.id {
            return Err(INVALID);
        }
        Ok(event.event.timer.as_ref().map(|t| HandleRef {
            source: event.event.source,
            timer: t,
        }))
    }
    fn start_nano_timer(
        &mut self,
        gpu: &Self::Gpu,
        handle: &Self::Handle,
        ns: core::num::NonZeroU64,
    ) -> Result<ExecutedStatus, NvStatus> {
        if handle.source != self.source.id || !gpu.same_owner(&self.source.gpu) {
            return Err(INVALID);
        }
        let state = handle.timer.callback().map_err(|_| INVALID)?;
        if state.failure.load(Ordering::Acquire) != 0 || state.closing.load(Ordering::Acquire) {
            return Err(INVALID);
        }
        handle.timer.start_relative(ns.get()).map_err(|_| INVALID)?;
        Ok(ExecutedStatus::completed(NvStatus::OK))
    }
    fn event_flags(&mut self, event: &Self::Event) -> Result<u32, NvStatus> {
        if event.event.source != self.source.id {
            return Err(INVALID);
        }
        event.event.flags().map_err(|_| INVALID)
    }
    fn set_event_flags(&mut self, event: &Self::Event, flags: u32) -> Result<(), NvStatus> {
        if event.event.source != self.source.id {
            return Err(INVALID);
        }
        event.event.fields().map_err(|_| INVALID)?.set_flags(flags);
        Ok(())
    }
    fn diagnostic(&mut self, event: load::Diagnostic) -> Result<(), NvStatus> {
        self.diagnostics.event_diagnostic(event)
    }
}
