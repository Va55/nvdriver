//! Selected580 timer scheduling016384 and alarm/countdown059642/059655.
//! The caller retains the real timer/GPU/lock/register/time owners. Scheduling
//! completion is not alarm delivery, callback completion, or GPU readiness.
use crate::gpu::bringup::ExecutedStatus;
use nv_rs_abi::NvStatus;

pub const ALARM: u32 = 0x9420;
pub const COUNTDOWN: u32 = 0x9428;
pub const ALARM_ATTEMPTS: u8 = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Diagnostic {
    AccessStateRejected8d,
    RetryLimitAf,
}
/// Output AND executed status of original059578 (059579 supplies flags0).
/// Original writes u64::MAX on its executed GPU-state errors. Providers must
/// supply that actual output, rather than converting an executed error to an
/// unavailable primitive or silently replacing the timestamp.
pub struct TimeRead {
    pub value: u64,
    pub status: ExecutedStatus,
}
pub trait Io {
    /// Live timer fields, read at the original decision points. No defaults.
    fn disabled_24c(&mut self) -> Result<u8, NvStatus>;
    fn countdown_248(&mut self) -> Result<u8, NvStatus>;
    /// Actual GPU software field, NOT an MMIO offset or RM-lock predicate.
    fn gpu_access_state_908(&mut self) -> Result<u32, NvStatus>;
    /// Actual053912 timer register write, preserving its forwarded flags.
    fn write_timer(&mut self, offset: u32, value: u32, flags: u64) -> Result<(), NvStatus>;
    fn read_time_flags0(&mut self) -> Result<TimeRead, NvStatus>;
    /// Actual selected timer+1e8 invocation with original flags0. Low byte is
    /// significant in the original caller; no implicit successful fallback.
    fn alarm_pending_flags0(&mut self) -> Result<u8, NvStatus>;
    fn diagnostic(&mut self, diagnostic: Diagnostic) -> Result<(), NvStatus>;
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub write_attempts: u8,
    pub writes_completed: u8,
    pub time_attempts: u8,
    pub time_reads_completed: u8,
    pub pending_attempts: u8,
    pub pending_reads_completed: u8,
    pub executed_time_errors: u8,
    pub last_time_status: Option<NvStatus>,
    pub current_deadline: u64,
    pub last_write: Option<(u32, u32, u64)>,
}
/// Replacement-side retained progress/quarantine, not an original timer-ready
/// field. Keep this with the same actual owner across calls. An unavailable
/// operation preserves all completed effects and forbids a successful retry;
/// actual owner recovery must create a new scheduling state explicitly.
pub struct State {
    progress: Progress,
    unavailable: Option<NvStatus>,
}
impl State {
    pub fn from_owner() -> Self {
        Self {
            progress: Progress::default(),
            unavailable: None,
        }
    }
    pub fn progress(&self) -> Progress {
        self.progress
    }
    pub fn unavailable(&self) -> Option<NvStatus> {
        self.unavailable
    }
    fn begin(&mut self, deadline: u64) -> Result<(), NvStatus> {
        if let Some(error) = self.unavailable {
            return Err(error);
        }
        self.progress = Progress {
            current_deadline: deadline,
            ..Progress::default()
        };
        Ok(())
    }
    fn retain<T>(&mut self, result: Result<T, NvStatus>) -> Result<T, NvStatus> {
        if let Err(error) = result {
            self.unavailable = Some(error);
        }
        result
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlarmStop {
    Future,
    Pending,
    RetryLimit,
    AccessRejected,
}
pub struct AlarmReceipt {
    pub executed: ExecutedStatus,
    pub stop: AlarmStop,
    pub attempts: u8,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Branch {
    Disabled,
    Alarm,
    Countdown,
}
pub struct ScheduleReceipt {
    pub branch: Branch,
    /// Original016384 returns void and ignores the actual chosen child status.
    /// This records that executed result without giving it outer-error meaning.
    pub ignored_dispatch_status: Option<NvStatus>,
    pub ignored_time_status: Option<NvStatus>,
}
fn write<I: Io>(
    io: &mut I,
    state: &mut State,
    offset: u32,
    value: u32,
    flags: u64,
) -> Result<(), NvStatus> {
    state.progress.write_attempts += 1;
    state.progress.last_write = Some((offset, value, flags));
    state.retain(io.write_timer(offset, value, flags))?;
    state.progress.writes_completed += 1;
    Ok(())
}
fn time<I: Io>(io: &mut I, state: &mut State) -> Result<TimeRead, NvStatus> {
    state.progress.time_attempts += 1;
    let sample = state.retain(io.read_time_flags0())?;
    state.progress.time_reads_completed += 1;
    let status = sample.status.status();
    state.progress.last_time_status = Some(status);
    if status != NvStatus::OK {
        state.progress.executed_time_errors += 1;
    }
    Ok(sample)
}
fn alarm<I: Io>(
    io: &mut I,
    state: &mut State,
    mut deadline: u64,
    flags: u64,
) -> Result<AlarmReceipt, NvStatus> {
    if state.retain(io.gpu_access_state_908())? & 0x00ff_ff00 != 0 {
        state.retain(io.diagnostic(Diagnostic::AccessStateRejected8d))?;
        return Ok(AlarmReceipt {
            executed: ExecutedStatus::completed(NvStatus(0x11)),
            stop: AlarmStop::AccessRejected,
            attempts: 0,
        });
    }
    let mut lateness = 250u64;
    for attempts in 1..=ALARM_ATTEMPTS {
        write(io, state, ALARM, deadline as u32, flags)?;
        let now = time(io, state)?.value;
        if now < deadline {
            return Ok(AlarmReceipt {
                executed: ExecutedStatus::completed(NvStatus::OK),
                stop: AlarmStop::Future,
                attempts,
            });
        }
        state.progress.pending_attempts += 1;
        let pending = state.retain(io.alarm_pending_flags0())?;
        state.progress.pending_reads_completed += 1;
        if pending != 0 {
            return Ok(AlarmReceipt {
                executed: ExecutedStatus::completed(NvStatus::OK),
                stop: AlarmStop::Pending,
                attempts,
            });
        }
        deadline = now.wrapping_add(lateness);
        state.progress.current_deadline = deadline;
        lateness *= 2;
    }
    state.retain(io.diagnostic(Diagnostic::RetryLimitAf))?;
    Ok(AlarmReceipt {
        executed: ExecutedStatus::completed(NvStatus::OK),
        stop: AlarmStop::RetryLimit,
        attempts: ALARM_ATTEMPTS,
    })
}
/// Actual059642: up to24 complete write/time/pending attempts. The original
/// retry-limit diagnostic still returns executed NV_OK, never a timeout status.
pub fn program_alarm<I: Io>(
    io: &mut I,
    state: &mut State,
    deadline: u64,
    write_flags: u64,
) -> Result<AlarmReceipt, NvStatus> {
    state.begin(deadline)?;
    alarm(io, state, deadline, write_flags)
}
/// Actual059655 ignores the GPU908 access-state predicate and writes COUNTDOWN
/// once. The caller still needs real access ownership independently.
pub fn program_countdown<I: Io>(
    io: &mut I,
    state: &mut State,
    delta: u32,
    write_flags: u64,
) -> Result<ExecutedStatus, NvStatus> {
    state.begin(u64::from(delta))?;
    write(io, state, COUNTDOWN, delta, write_flags)?;
    Ok(ExecutedStatus::completed(NvStatus::OK))
}
/// Actual016384. Re-read live24c/248 on each call, use original unsigned64
/// time comparison and wrapping32-bit countdown subtraction. Executed time and
/// selected child errors are ignored; unavailable primitives remain outerErr.
pub fn schedule<I: Io>(
    io: &mut I,
    state: &mut State,
    deadline: u64,
) -> Result<ScheduleReceipt, NvStatus> {
    state.begin(deadline)?;
    if state.retain(io.disabled_24c())? != 0 {
        return Ok(ScheduleReceipt {
            branch: Branch::Disabled,
            ignored_dispatch_status: None,
            ignored_time_status: None,
        });
    }
    if state.retain(io.countdown_248())? == 0 {
        let result = alarm(io, state, deadline, 0)?;
        return Ok(ScheduleReceipt {
            branch: Branch::Alarm,
            ignored_dispatch_status: Some(result.executed.status()),
            ignored_time_status: state.progress.last_time_status,
        });
    }
    let sample = time(io, state)?;
    let delta = if sample.value < deadline {
        (deadline as u32).wrapping_sub(sample.value as u32)
    } else {
        0
    };
    write(io, state, COUNTDOWN, delta, 0)?;
    Ok(ScheduleReceipt {
        branch: Branch::Countdown,
        ignored_dispatch_status: Some(NvStatus::OK),
        ignored_time_status: Some(sample.status.status()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockIo {
        disabled: u8,
        countdown: u8,
        access_908: u32,
        times: [TimeRead; 26],
        time_pos: usize,
        pendings: [u8; 26],
        pending_pos: usize,
        fail_write_at: Option<usize>,
        writes: [(u32, u32, u64); 26],
        write_len: usize,
        access_reads: usize,
        countdown_reads: usize,
        disabled_reads: usize,
        total_calls: usize,
        diagnostics: [Option<Diagnostic>; 4],
        diag_len: usize,
    }

    impl MockIo {
        fn new() -> Self {
            Self {
                disabled: 0,
                countdown: 0,
                access_908: 0,
                times: [const {
                    TimeRead {
                        value: 0,
                        status: ExecutedStatus::completed(NvStatus::OK),
                    }
                }; 26],
                time_pos: 0,
                pendings: [0; 26],
                pending_pos: 0,
                fail_write_at: None,
                writes: [(0, 0, 0); 26],
                write_len: 0,
                access_reads: 0,
                countdown_reads: 0,
                disabled_reads: 0,
                total_calls: 0,
                diagnostics: [None; 4],
                diag_len: 0,
            }
        }
    }

    impl Io for MockIo {
        fn disabled_24c(&mut self) -> Result<u8, NvStatus> {
            self.total_calls += 1;
            self.disabled_reads += 1;
            Ok(self.disabled)
        }

        fn countdown_248(&mut self) -> Result<u8, NvStatus> {
            self.total_calls += 1;
            self.countdown_reads += 1;
            Ok(self.countdown)
        }

        fn gpu_access_state_908(&mut self) -> Result<u32, NvStatus> {
            self.total_calls += 1;
            self.access_reads += 1;
            Ok(self.access_908)
        }

        fn write_timer(&mut self, offset: u32, value: u32, flags: u64) -> Result<(), NvStatus> {
            self.total_calls += 1;
            let attempt = self.write_len + 1;
            if self.fail_write_at == Some(attempt) {
                return Err(NvStatus(0x40));
            }
            self.writes[self.write_len] = (offset, value, flags);
            self.write_len += 1;
            Ok(())
        }

        fn read_time_flags0(&mut self) -> Result<TimeRead, NvStatus> {
            self.total_calls += 1;
            let sample = TimeRead {
                value: self.times[self.time_pos].value,
                status: self.times[self.time_pos].status,
            };
            self.time_pos += 1;
            Ok(sample)
        }

        fn alarm_pending_flags0(&mut self) -> Result<u8, NvStatus> {
            self.total_calls += 1;
            let val = self.pendings[self.pending_pos];
            self.pending_pos += 1;
            Ok(val)
        }

        fn diagnostic(&mut self, diagnostic: Diagnostic) -> Result<(), NvStatus> {
            self.total_calls += 1;
            self.diagnostics[self.diag_len] = Some(diagnostic);
            self.diag_len += 1;
            Ok(())
        }
    }

    #[test]
    fn program_alarm_handles_access_rejection_future_pending_backoff_and_retry_limit() {
        // Access state bits 23:8 nonzero -> AccessRejected with NvStatus(0x11) and zero writes.
        let mut io = MockIo::new();
        io.access_908 = 0x0000_0100;
        let mut state = State::from_owner();
        let r = program_alarm(&mut io, &mut state, 1000, 7).unwrap();
        assert_eq!(r.executed, ExecutedStatus::completed(NvStatus(0x11)));
        assert_eq!(r.stop, AlarmStop::AccessRejected);
        assert_eq!(r.attempts, 0);
        assert_eq!(io.write_len, 0);
        assert_eq!(
            &io.diagnostics[..io.diag_len],
            &[Some(Diagnostic::AccessStateRejected8d)]
        );

        // Unrelated bits outside 0x00ff_ff00 are ignored; now < deadline stops on attempt 1.
        let mut io = MockIo::new();
        io.access_908 = 0xff00_00ff;
        io.times[0].value = 900;
        let r = program_alarm(&mut io, &mut state, 0x1_0000_03e8, 0x55).unwrap();
        assert_eq!(r.executed, ExecutedStatus::completed(NvStatus::OK));
        assert_eq!(r.stop, AlarmStop::Future);
        assert_eq!(r.attempts, 1);
        assert_eq!(&io.writes[..io.write_len], &[(ALARM, 0x03e8, 0x55)]);
        assert_eq!(state.progress().writes_completed, 1);
        assert_eq!(state.progress().pending_reads_completed, 0);

        // now >= deadline with pending != 0 stops as AlarmStop::Pending.
        let mut io = MockIo::new();
        io.times[0].value = 1000;
        io.pendings[0] = 1;
        let r = program_alarm(&mut io, &mut state, 1000, 0).unwrap();
        assert_eq!(r.stop, AlarmStop::Pending);
        assert_eq!(r.attempts, 1);
        assert_eq!(state.progress().pending_reads_completed, 1);

        // Exponential backoff: attempt 1 writes 1000 (now=1000 -> +250=1250),
        // attempt 2 writes 1250 (now=1300 -> +500=1800), attempt 3 writes 1800 (now=1700 < 1800).
        let mut io = MockIo::new();
        io.times[0].value = 1000;
        io.times[1].value = 1300;
        io.times[2].value = 1700;
        let r = program_alarm(&mut io, &mut state, 1000, 3).unwrap();
        assert_eq!(r.stop, AlarmStop::Future);
        assert_eq!(r.attempts, 3);
        assert_eq!(
            &io.writes[..io.write_len],
            &[(ALARM, 1000, 3), (ALARM, 1250, 3), (ALARM, 1800, 3)]
        );
        assert_eq!(state.progress().current_deadline, 1800);

        // 24 missed attempts emit Diagnostic::RetryLimitAf while still returning executed NV_OK.
        let mut io = MockIo::new();
        for t in io.times.iter_mut() {
            t.value = u64::MAX;
        }
        let r = program_alarm(&mut io, &mut state, 1000, 0).unwrap();
        assert_eq!(r.executed, ExecutedStatus::completed(NvStatus::OK));
        assert_eq!(r.stop, AlarmStop::RetryLimit);
        assert_eq!(r.attempts, ALARM_ATTEMPTS);
        assert_eq!(io.write_len, usize::from(ALARM_ATTEMPTS));
        assert_eq!(
            &io.diagnostics[..io.diag_len],
            &[Some(Diagnostic::RetryLimitAf)]
        );
    }

    #[test]
    fn program_countdown_ignores_access_state_and_unavailable_quarantines_state() {
        let mut io = MockIo::new();
        io.access_908 = 0x00ff_ff00; // ignored by program_countdown
        let mut state = State::from_owner();
        assert_eq!(
            program_countdown(&mut io, &mut state, 0x1234, 9),
            Ok(ExecutedStatus::completed(NvStatus::OK))
        );
        assert_eq!(io.access_reads, 0);
        assert_eq!(&io.writes[..io.write_len], &[(COUNTDOWN, 0x1234, 9)]);

        // Write failure quarantines State, retains partial progress, and blocks subsequent calls.
        let mut io = MockIo::new();
        io.fail_write_at = Some(1);
        assert_eq!(
            program_countdown(&mut io, &mut state, 0x5678, 2),
            Err(NvStatus(0x40))
        );
        assert_eq!(state.unavailable(), Some(NvStatus(0x40)));
        assert_eq!(state.progress().write_attempts, 1);
        assert_eq!(state.progress().writes_completed, 0);
        assert_eq!(state.progress().last_write, Some((COUNTDOWN, 0x5678, 2)));

        // Quarantined state rejects all entrypoints without touching io.
        io.fail_write_at = None;
        let calls_before = io.total_calls;
        assert_eq!(calls_before, 1);
        assert_eq!(
            program_alarm(&mut io, &mut state, 500, 0).err(),
            Some(NvStatus(0x40))
        );
        assert_eq!(io.total_calls, calls_before);
        assert_eq!(
            program_countdown(&mut io, &mut state, 500, 0),
            Err(NvStatus(0x40))
        );
        assert_eq!(io.total_calls, calls_before);
        assert_eq!(
            schedule(&mut io, &mut state, 500).err(),
            Some(NvStatus(0x40))
        );
        assert_eq!(io.total_calls, calls_before);
        assert_eq!(io.write_len, 0);
        assert_eq!(io.access_reads, 0);
        assert_eq!(io.countdown_reads, 0);
        assert_eq!(io.disabled_reads, 0);
    }

    #[test]
    fn schedule_routes_disabled_alarm_and_countdown_with_wrapping_delta_and_error_recording() {
        // Disabled branch reads disabled_24c once and skips countdown_248 and register writes.
        let mut io = MockIo::new();
        io.disabled = 1;
        let mut state = State::from_owner();
        let r = schedule(&mut io, &mut state, 5000).unwrap();
        assert_eq!(r.branch, Branch::Disabled);
        assert_eq!(r.ignored_dispatch_status, None);
        assert_eq!(r.ignored_time_status, None);
        assert_eq!(io.disabled_reads, 1);
        assert_eq!(io.countdown_reads, 0);
        assert_eq!(io.write_len, 0);
        assert_eq!(io.total_calls, 1);

        // Alarm branch records ignored dispatch and time statuses.
        let mut io = MockIo::new();
        io.times[0] = TimeRead {
            value: 100,
            status: ExecutedStatus::completed(NvStatus(0xf)),
        };
        let r = schedule(&mut io, &mut state, 500).unwrap();
        assert_eq!(r.branch, Branch::Alarm);
        assert_eq!(r.ignored_dispatch_status, Some(NvStatus::OK));
        assert_eq!(r.ignored_time_status, Some(NvStatus(0xf)));
        assert_eq!(state.progress().executed_time_errors, 1);
        assert_eq!(&io.writes[..io.write_len], &[(ALARM, 500, 0)]);

        // Countdown branch with sample < deadline computes wrapping 32-bit difference.
        let mut io = MockIo::new();
        io.countdown = 1;
        io.times[0] = TimeRead {
            value: 0x0000_0000_ffff_fff0,
            status: ExecutedStatus::completed(NvStatus::OK),
        };
        let r = schedule(&mut io, &mut state, 0x0000_0001_0000_0010).unwrap();
        assert_eq!(r.branch, Branch::Countdown);
        assert_eq!(r.ignored_dispatch_status, Some(NvStatus::OK));
        assert_eq!(r.ignored_time_status, Some(NvStatus::OK));
        assert_eq!(&io.writes[..io.write_len], &[(COUNTDOWN, 0x20, 0)]);

        // Countdown branch with executed time error (u64::MAX >= deadline) writes 0 and records status.
        let mut io = MockIo::new();
        io.countdown = 1;
        io.times[0] = TimeRead {
            value: u64::MAX,
            status: ExecutedStatus::completed(NvStatus(0x10)),
        };
        let r = schedule(&mut io, &mut state, 0x1000).unwrap();
        assert_eq!(r.branch, Branch::Countdown);
        assert_eq!(r.ignored_time_status, Some(NvStatus(0x10)));
        assert_eq!(&io.writes[..io.write_len], &[(COUNTDOWN, 0, 0)]);
    }
}
