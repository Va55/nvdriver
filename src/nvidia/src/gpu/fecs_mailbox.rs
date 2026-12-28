//! Selected GR mailbox primitives from original033685/031747/055403.
//! Providers must own operational FECS, serialized GPU access, real timeout,
//! scheduling and failure-reporting services. Completion is not GR readiness.
use super::registers::RegisterIo;
use nv_rs_abi::NvStatus;
pub const PENDING: NvStatus = NvStatus(0x10005);
pub const FAILED: NvStatus = NvStatus(0xffff);
pub const TIMEOUT: NvStatus = NvStatus(0x65);
const MAILBOX_BASE: u32 = 0x409800;
const MAILBOX_COUNT: u32 = 16; // selected032892, not a universal GPU limit
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Condition {
    pub operation: u32,
    pub value: u32,
}
impl Condition {
    fn matches(self, value: u32) -> Option<bool> {
        Some(match self.operation {
            0 => value == self.value,
            1 => value != self.value,
            2 => value & self.value != 0,
            3 => value < self.value,
            4 => value <= self.value,
            5 => false,
            _ => return None,
        })
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Success,
    Failure,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Evaluation {
    pub status: NvStatus,
    pub invalid: Option<(Side, u32)>,
}
/// Success is tested first: an invalid failure operator is not examined once
/// success matches. Preserve this original ordering for malformed conditions.
pub fn evaluate(value: u32, success: Condition, failure: Condition) -> Evaluation {
    let mut result = Evaluation {
        status: PENDING,
        invalid: None,
    };
    for (side, condition) in [(Side::Success, success), (Side::Failure, failure)] {
        match condition.matches(value) {
            Some(false) => (),
            Some(true) => {
                result.status = if side == Side::Success {
                    NvStatus::OK
                } else {
                    FAILED
                };
                return result;
            }
            None => {
                result.status = FAILED;
                result.invalid = Some((side, condition.operation));
                return result;
            }
        }
    }
    result
}
#[derive(Debug, PartialEq, Eq)]
pub enum Error<E> {
    Mailbox,
    Register(NvStatus),
    Unavailable(E),
}
pub struct Submission {
    pub method: u32,
    pub data: u32,
    /// Original zero means skip this clear, not clear mailbox0.
    pub clear_index: u32,
    pub clear_value: u32,
}
pub trait SubmitIo: RegisterIo {
    type Unavailable;
    /// Actual033685 power/cache preparation, including the method6/8 special
    /// case and live Lpwr/context providers. Missing is not absent hardware.
    fn prepare_submit(&mut self, raw_method: u32) -> Result<(), Self::Unavailable>;
}
pub fn submit<I: SubmitIo>(io: &mut I, command: Submission) -> Result<(), Error<I::Unavailable>> {
    if command.clear_index >= MAILBOX_COUNT {
        return Err(Error::Mailbox);
    }
    io.prepare_submit(command.method)
        .map_err(Error::Unavailable)?;
    if command.clear_index != 0 {
        io.write32(MAILBOX_BASE + command.clear_index * 4, command.clear_value)
            .map_err(Error::Register)?;
    }
    io.write32(0x409500, command.data)
        .map_err(Error::Register)?;
    io.write32(0x409504, command.method & 0xfff)
        .map_err(Error::Register)
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub interval: u32,
    pub flags: u32,
}
pub struct Timing {
    pub field_1e18: u32,
    pub field_90e: bool,
    pub field_4de2: bool,
}
impl Timing {
    pub fn window(&self) -> Window {
        Window {
            interval: self
                .field_1e18
                .wrapping_mul(if self.field_90e || self.field_4de2 {
                    5_000_000
                } else {
                    500_000
                }),
            flags: if self.field_4de2 { 4 } else { 0 },
        }
    }
}
pub struct Request {
    pub index: u32,
    pub success: Condition,
    pub failure: Condition,
    pub extra_work: bool,
    pub timing: Timing,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    Timeout,
    Rejected,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Completion {
    pub status: NvStatus,
    pub value: u32,
}
pub trait WaitIo: RegisterIo {
    type Unavailable;
    /// Original059492 executed status is ignored, but unavailable execution is
    /// an outer failure. This requires the real owned thread-timeout entry.
    fn reset_timeout(&mut self) -> Result<NvStatus, Self::Unavailable>;
    fn start_timer(&mut self, window: Window) -> Result<(), Self::Unavailable>;
    fn check_timeout(&mut self) -> Result<NvStatus, Self::Unavailable>;
    fn invalid_condition(&mut self, side: Side, operation: u32) -> Result<(), Self::Unavailable>;
    fn extra_work_033180(&mut self) -> Result<(), Self::Unavailable>;
    fn yield_049819(&mut self) -> Result<(), Self::Unavailable>;
    /// Actual027616 flags3000000/4000000, GR530 and047869 reporting in order.
    fn report_failure(
        &mut self,
        kind: FailureKind,
        tag: u32,
        index: u32,
        value: u32,
    ) -> Result<(), Self::Unavailable>;
}
pub fn wait<I: WaitIo>(io: &mut I, request: Request) -> Result<Completion, Error<I::Unavailable>> {
    if request.index >= MAILBOX_COUNT {
        return Err(Error::Mailbox);
    }
    let _executed_reset_status = io.reset_timeout().map_err(Error::Unavailable)?;
    io.start_timer(request.timing.window())
        .map_err(Error::Unavailable)?;
    let mut timeout = NvStatus::OK;
    loop {
        let value = io
            .read32(MAILBOX_BASE + request.index * 4)
            .map_err(Error::Register)?;
        let evaluation = evaluate(value, request.success, request.failure);
        if let Some((side, operation)) = evaluation.invalid {
            io.invalid_condition(side, operation)
                .map_err(Error::Unavailable)?;
        }
        // An expired timer does not override a successful final mailbox read.
        let status = if evaluation.status != PENDING {
            evaluation.status
        } else if timeout == TIMEOUT {
            TIMEOUT
        } else {
            timeout = io.check_timeout().map_err(Error::Unavailable)?;
            if request.extra_work {
                io.extra_work_033180().map_err(Error::Unavailable)?;
            }
            io.yield_049819().map_err(Error::Unavailable)?;
            continue;
        };
        if status != NvStatus::OK {
            let kind = if status == TIMEOUT {
                FailureKind::Timeout
            } else {
                FailureKind::Rejected
            };
            // Original uses argument8 as both the failure threshold and tag.
            io.report_failure(kind, request.failure.value, request.index, value)
                .map_err(Error::Unavailable)?;
        }
        return Ok(Completion { status, value });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluate_covers_all_operators_precedence_and_invalid_sides() {
        let never = Condition {
            operation: 5,
            value: 0,
        };
        assert_eq!(
            evaluate(
                42,
                Condition {
                    operation: 0,
                    value: 42
                },
                never
            ),
            Evaluation {
                status: NvStatus::OK,
                invalid: None,
            }
        );
        assert_eq!(
            evaluate(
                41,
                Condition {
                    operation: 0,
                    value: 42
                },
                never
            ),
            Evaluation {
                status: PENDING,
                invalid: None,
            }
        );
        assert_eq!(
            evaluate(
                1,
                Condition {
                    operation: 1,
                    value: 0
                },
                never
            )
            .status,
            NvStatus::OK
        );
        assert_eq!(
            evaluate(
                0x10,
                Condition {
                    operation: 2,
                    value: 0x30
                },
                never
            )
            .status,
            NvStatus::OK
        );
        assert_eq!(
            evaluate(
                0x04,
                Condition {
                    operation: 2,
                    value: 0x30
                },
                never
            )
            .status,
            PENDING
        );
        assert_eq!(
            evaluate(
                5,
                Condition {
                    operation: 3,
                    value: 6
                },
                never
            )
            .status,
            NvStatus::OK
        );
        assert_eq!(
            evaluate(
                6,
                Condition {
                    operation: 3,
                    value: 6
                },
                never
            )
            .status,
            PENDING
        );
        assert_eq!(
            evaluate(
                6,
                Condition {
                    operation: 4,
                    value: 6
                },
                never
            )
            .status,
            NvStatus::OK
        );
        assert_eq!(
            evaluate(
                7,
                Condition {
                    operation: 4,
                    value: 6
                },
                never
            )
            .status,
            PENDING
        );

        // Success is checked first: an invalid failure operator is ignored when success matches.
        assert_eq!(
            evaluate(
                1,
                Condition {
                    operation: 0,
                    value: 1
                },
                Condition {
                    operation: 99,
                    value: 0,
                },
            ),
            Evaluation {
                status: NvStatus::OK,
                invalid: None,
            }
        );

        // Invalid success operator fails immediately with Side::Success.
        assert_eq!(
            evaluate(
                1,
                Condition {
                    operation: 6,
                    value: 1,
                },
                Condition {
                    operation: 7,
                    value: 1,
                },
            ),
            Evaluation {
                status: FAILED,
                invalid: Some((Side::Success, 6)),
            }
        );

        // Non-matching success + matching failure returns FAILED with invalid: None.
        assert_eq!(
            evaluate(
                0xbad,
                Condition {
                    operation: 0,
                    value: 1
                },
                Condition {
                    operation: 0,
                    value: 0xbad,
                },
            ),
            Evaluation {
                status: FAILED,
                invalid: None,
            }
        );

        // Non-matching success + invalid failure operator reports Side::Failure.
        assert_eq!(
            evaluate(
                0,
                never,
                Condition {
                    operation: 7,
                    value: 0,
                },
            ),
            Evaluation {
                status: FAILED,
                invalid: Some((Side::Failure, 7)),
            }
        );
    }

    #[test]
    fn timing_window_scales_interval_and_sets_flags() {
        assert_eq!(
            Timing {
                field_1e18: 3,
                field_90e: false,
                field_4de2: false,
            }
            .window(),
            Window {
                interval: 1_500_000,
                flags: 0,
            }
        );
        assert_eq!(
            Timing {
                field_1e18: 3,
                field_90e: true,
                field_4de2: false,
            }
            .window(),
            Window {
                interval: 15_000_000,
                flags: 0,
            }
        );
        assert_eq!(
            Timing {
                field_1e18: 3,
                field_90e: false,
                field_4de2: true,
            }
            .window(),
            Window {
                interval: 15_000_000,
                flags: 4,
            }
        );
        assert_eq!(
            Timing {
                field_1e18: u32::MAX,
                field_90e: false,
                field_4de2: false,
            }
            .window()
            .interval,
            u32::MAX.wrapping_mul(500_000)
        );
    }

    struct MockSubmit {
        fail_prepare: Option<u8>,
        fail_write_at: Option<u32>,
        prepared: Option<u32>,
        writes: [(u32, u32); 4],
        write_len: usize,
    }

    impl MockSubmit {
        fn new() -> Self {
            Self {
                fail_prepare: None,
                fail_write_at: None,
                prepared: None,
                writes: [(0, 0); 4],
                write_len: 0,
            }
        }
    }

    impl RegisterIo for MockSubmit {
        fn read32(&mut self, _offset: u32) -> Result<u32, NvStatus> {
            unreachable!("submit must not read registers")
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if self.fail_write_at == Some(offset) {
                return Err(NvStatus(0x40));
            }
            self.writes[self.write_len] = (offset, value);
            self.write_len += 1;
            Ok(())
        }
    }

    impl SubmitIo for MockSubmit {
        type Unavailable = u8;

        fn prepare_submit(&mut self, raw_method: u32) -> Result<(), u8> {
            if let Some(e) = self.fail_prepare {
                return Err(e);
            }
            self.prepared = Some(raw_method);
            Ok(())
        }
    }

    #[test]
    fn submit_validates_mailbox_index_skips_zero_clear_and_masks_method() {
        let mut io = MockSubmit::new();
        assert_eq!(
            submit(
                &mut io,
                Submission {
                    method: 0x1234,
                    data: 0x55,
                    clear_index: MAILBOX_COUNT,
                    clear_value: 0,
                },
            ),
            Err(Error::Mailbox)
        );
        assert_eq!(io.prepared, None);
        assert_eq!(io.write_len, 0);

        io.fail_prepare = Some(9);
        assert_eq!(
            submit(
                &mut io,
                Submission {
                    method: 0x1234,
                    data: 0x55,
                    clear_index: 1,
                    clear_value: 0xaa,
                },
            ),
            Err(Error::Unavailable(9))
        );
        assert_eq!(io.write_len, 0);

        // clear_index == 0 skips mailbox clear and masks method to 12 bits.
        let mut io = MockSubmit::new();
        assert_eq!(
            submit(
                &mut io,
                Submission {
                    method: 0xdead_0abc,
                    data: 0x1122_3344,
                    clear_index: 0,
                    clear_value: 0xffff,
                },
            ),
            Ok(())
        );
        assert_eq!(io.prepared, Some(0xdead_0abc));
        assert_eq!(
            &io.writes[..io.write_len],
            &[(0x409500, 0x1122_3344), (0x409504, 0x0abc)]
        );

        // Nonzero clear_index clears MAILBOX_BASE + clear_index * 4 before data/method.
        let mut io = MockSubmit::new();
        assert_eq!(
            submit(
                &mut io,
                Submission {
                    method: 0x2008,
                    data: 7,
                    clear_index: 3,
                    clear_value: 0xcafe,
                },
            ),
            Ok(())
        );
        assert_eq!(
            &io.writes[..io.write_len],
            &[(0x40980c, 0xcafe), (0x409500, 7), (0x409504, 0x0008)]
        );

        // Register write failure propagates as Error::Register.
        let mut io = MockSubmit::new();
        io.fail_write_at = Some(0x409500);
        assert_eq!(
            submit(
                &mut io,
                Submission {
                    method: 1,
                    data: 2,
                    clear_index: 0,
                    clear_value: 0,
                },
            ),
            Err(Error::Register(NvStatus(0x40)))
        );
    }

    struct MockWait {
        reads: [u32; 4],
        read_pos: usize,
        last_offset: Option<u32>,
        timeouts: [NvStatus; 4],
        timeout_pos: usize,
        reset_calls: usize,
        timer_window: Option<Window>,
        extra_calls: usize,
        yield_calls: usize,
        invalid_seen: Option<(Side, u32)>,
        failure_seen: Option<(FailureKind, u32, u32, u32)>,
    }

    impl MockWait {
        fn new(reads: [u32; 4], timeouts: [NvStatus; 4]) -> Self {
            Self {
                reads,
                read_pos: 0,
                last_offset: None,
                timeouts,
                timeout_pos: 0,
                reset_calls: 0,
                timer_window: None,
                extra_calls: 0,
                yield_calls: 0,
                invalid_seen: None,
                failure_seen: None,
            }
        }
    }

    impl RegisterIo for MockWait {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.last_offset = Some(offset);
            let value = self.reads[self.read_pos];
            self.read_pos += 1;
            Ok(value)
        }

        fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
            unreachable!("wait must not write registers")
        }
    }

    impl WaitIo for MockWait {
        type Unavailable = u8;

        fn reset_timeout(&mut self) -> Result<NvStatus, u8> {
            self.reset_calls += 1;
            // Non-OK executed reset status is deliberately ignored by wait().
            Ok(NvStatus(0x33))
        }

        fn start_timer(&mut self, window: Window) -> Result<(), u8> {
            self.timer_window = Some(window);
            Ok(())
        }

        fn check_timeout(&mut self) -> Result<NvStatus, u8> {
            let status = self.timeouts[self.timeout_pos];
            self.timeout_pos += 1;
            Ok(status)
        }

        fn invalid_condition(&mut self, side: Side, operation: u32) -> Result<(), u8> {
            self.invalid_seen = Some((side, operation));
            Ok(())
        }

        fn extra_work_033180(&mut self) -> Result<(), u8> {
            self.extra_calls += 1;
            Ok(())
        }

        fn yield_049819(&mut self) -> Result<(), u8> {
            self.yield_calls += 1;
            Ok(())
        }

        fn report_failure(
            &mut self,
            kind: FailureKind,
            tag: u32,
            index: u32,
            value: u32,
        ) -> Result<(), u8> {
            self.failure_seen = Some((kind, tag, index, value));
            Ok(())
        }
    }

    #[test]
    fn wait_handles_bounds_final_read_over_timeout_timeout_failure_and_invalid_operator() {
        let timing = Timing {
            field_1e18: 2,
            field_90e: false,
            field_4de2: true,
        };

        // Out-of-range mailbox index rejected before reset_timeout.
        let mut io = MockWait::new([0; 4], [NvStatus::OK; 4]);
        assert_eq!(
            wait(
                &mut io,
                Request {
                    index: MAILBOX_COUNT,
                    success: Condition {
                        operation: 0,
                        value: 1
                    },
                    failure: Condition {
                        operation: 5,
                        value: 0
                    },
                    extra_work: false,
                    timing: Timing {
                        field_1e18: 1,
                        field_90e: false,
                        field_4de2: false,
                    },
                },
            ),
            Err(Error::Mailbox)
        );
        assert_eq!(io.reset_calls, 0);

        // Expired timeout on poll 1 still allows a matching final read on poll 2 to succeed.
        let mut io = MockWait::new(
            [0, 0xaa, 0, 0],
            [TIMEOUT, NvStatus::OK, NvStatus::OK, NvStatus::OK],
        );
        let done = wait(
            &mut io,
            Request {
                index: 2,
                success: Condition {
                    operation: 0,
                    value: 0xaa,
                },
                failure: Condition {
                    operation: 5,
                    value: 0x77,
                },
                extra_work: true,
                timing,
            },
        )
        .unwrap();
        assert_eq!(
            done,
            Completion {
                status: NvStatus::OK,
                value: 0xaa,
            }
        );
        assert_eq!(io.last_offset, Some(MAILBOX_BASE + 8));
        assert_eq!(
            io.timer_window,
            Some(Window {
                interval: 10_000_000,
                flags: 4,
            })
        );
        assert_eq!((io.extra_calls, io.yield_calls), (1, 1));
        assert_eq!(io.failure_seen, None);

        // Still PENDING after timeout reports FailureKind::Timeout with failure.value as tag.
        let mut io = MockWait::new(
            [0x10, 0x20, 0, 0],
            [TIMEOUT, NvStatus::OK, NvStatus::OK, NvStatus::OK],
        );
        let timed_out = wait(
            &mut io,
            Request {
                index: 5,
                success: Condition {
                    operation: 0,
                    value: 0xff,
                },
                failure: Condition {
                    operation: 5,
                    value: 0x999,
                },
                extra_work: false,
                timing: Timing {
                    field_1e18: 1,
                    field_90e: false,
                    field_4de2: false,
                },
            },
        )
        .unwrap();
        assert_eq!(
            timed_out,
            Completion {
                status: TIMEOUT,
                value: 0x20,
            }
        );
        assert_eq!((io.extra_calls, io.yield_calls), (0, 1));
        assert_eq!(
            io.failure_seen,
            Some((FailureKind::Timeout, 0x999, 5, 0x20))
        );

        // Invalid operator notifies invalid_condition and reports FailureKind::Rejected.
        let mut io = MockWait::new([0x55, 0, 0, 0], [NvStatus::OK; 4]);
        let rejected = wait(
            &mut io,
            Request {
                index: 1,
                success: Condition {
                    operation: 5,
                    value: 0,
                },
                failure: Condition {
                    operation: 8,
                    value: 0x444,
                },
                extra_work: false,
                timing: Timing {
                    field_1e18: 1,
                    field_90e: false,
                    field_4de2: false,
                },
            },
        )
        .unwrap();
        assert_eq!(
            rejected,
            Completion {
                status: FAILED,
                value: 0x55,
            }
        );
        assert_eq!(io.invalid_seen, Some((Side::Failure, 8)));
        assert_eq!(
            io.failure_seen,
            Some((FailureKind::Rejected, 0x444, 1, 0x55))
        );
    }
}
