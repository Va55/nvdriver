//! Original033664 GR load parent. Its large initialization child, Falcon and
//! context providers remain mandatory; a completed parent is not a CUDA-ready
//! capability. This module does not manufacture private NVOC heap images.
use core::mem::ManuallyDrop;
use nv_rs_abi::NvStatus;

/// Actual canonical Graphics configuration bytes, named by original offset
/// until their complete semantics have been recovered. No default is supplied.
pub struct Configuration {
    pub field_15ab: bool,
    pub field_1595: bool,
    pub field_15d3: bool,
    pub field_15e5: bool,
}
/// Owns the real GR/Falcon/context resources and serialized register access.
/// An unavailable service must return an error, never an invented completion.
/// Any resources published before an error remain owned by this provider.
pub trait Services {
    type Unavailable;
    fn read_control(&mut self) -> Result<u32, Self::Unavailable>;
    fn write_control(&mut self, value: u32) -> Result<(), Self::Unavailable>;
    fn prepare_033468(&mut self) -> Result<(), Self::Unavailable>;
    /// Actual033298 GPU/Graphics/deadline/initialize1 operation, including all
    /// selected register, context, firmware and ownership dependencies.
    fn initialize_033298(&mut self) -> Result<NvStatus, Self::Unavailable>;
    fn report_init_error(&mut self, status: NvStatus) -> Result<(), Self::Unavailable>;
    fn falcon_027641(&mut self) -> Result<(), Self::Unavailable>;
    fn query_c78(&mut self) -> Result<u32, Self::Unavailable>;
    fn falcon_method_80(&mut self) -> Result<(), Self::Unavailable>;
    fn finish_033505(&mut self) -> Result<(), Self::Unavailable>;
    fn method_1428(&mut self, flags: u32) -> Result<(), Self::Unavailable>;
    fn method_1438(&mut self, flags: u32) -> Result<(), Self::Unavailable>;
    /// Actual hardware quiescence, not software removal or a flag assignment.
    /// Failure retains every provider resource for a later recovery attempt.
    fn quiesce_for_teardown(&mut self) -> Result<(), Self::Unavailable>;
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    New,
    Loading,
    Complete,
    Quarantined,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Error<E> {
    State,
    Executed(NvStatus),
    Unavailable(E),
}
/// Retains the provider even when this wrapper is dropped: partially initialized
/// GR can still reference its memory. Explicit actual quiescence is required
/// before transferring it back to ordinary teardown ownership.
#[must_use = "retain GR resources through recovery and actual hardware quiescence"]
pub struct Load<S: Services> {
    services: ManuallyDrop<S>,
    configuration: Configuration,
    field_1591: bool,
    phase: Phase,
}
impl<S: Services> Load<S> {
    pub fn new(services: S, configuration: Configuration, field_1591: bool) -> Self {
        Self {
            services: ManuallyDrop::new(services),
            configuration,
            field_1591,
            phase: Phase::New,
        }
    }
    pub fn phase(&self) -> Phase {
        self.phase
    }
    /// Canonical original1591 byte only; this is not a hardware-ready predicate.
    pub fn field_1591(&self) -> bool {
        self.field_1591
    }
    pub fn services(&self) -> &S {
        &self.services
    }
    /// Borrow retained resources for actual recovery. This never clears the
    /// quarantine or allows another attempt after partial effects.
    pub fn with_recovery<R>(&mut self, recover: impl FnOnce(&mut S) -> R) -> Option<R> {
        if matches!(self.phase, Phase::Complete | Phase::Quarantined) {
            Some(recover(&mut self.services))
        } else {
            None
        }
    }
    /// Transfer resources back to ordinary teardown only after the actual
    /// provider completes quiescence. A failed attempt retains this owner.
    pub fn try_into_services_after_quiescence(mut self) -> Result<S, (Self, S::Unavailable)> {
        match self.services.quiesce_for_teardown() {
            Ok(()) => Ok(ManuallyDrop::into_inner(self.services)),
            Err(error) => Err((self, error)),
        }
    }
    pub fn run(&mut self, flags: u32) -> Result<(), Error<S::Unavailable>> {
        if self.phase != Phase::New {
            return Err(Error::State);
        }
        self.phase = Phase::Loading;
        let result = self.inner(flags);
        self.phase = if result.is_ok() {
            Phase::Complete
        } else {
            Phase::Quarantined
        };
        result
    }
    fn inner(&mut self, flags: u32) -> Result<(), Error<S::Unavailable>> {
        let unavailable = Error::Unavailable;
        let value = self.services.read_control().map_err(unavailable)?;
        self.services
            .write_control(value & !1)
            .map_err(unavailable)?;
        if flags & 4 != 0 && !self.configuration.field_15ab && !self.configuration.field_1595 {
            self.services.prepare_033468().map_err(unavailable)?;
        }
        let status = self.services.initialize_033298().map_err(unavailable)?;
        if status != NvStatus::OK {
            self.services
                .report_init_error(status)
                .map_err(unavailable)?;
            return Err(Error::Executed(status));
        }
        self.services.falcon_027641().map_err(unavailable)?;
        if self.services.query_c78().map_err(unavailable)? != 0 {
            self.services.falcon_method_80().map_err(unavailable)?;
        }
        self.services.finish_033505().map_err(unavailable)?;
        if flags & 4 != 0 && self.configuration.field_15d3 {
            self.services.method_1428(flags).map_err(unavailable)?;
        }
        if self.configuration.field_15e5 {
            self.services.method_1438(flags).map_err(unavailable)?;
        }
        self.field_1591 = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Step {
        ReadControl,
        WriteControl(u32),
        Prepare033468,
        Init033298,
        ReportInitError(NvStatus),
        Falcon027641,
        QueryC78,
        FalconMethod80,
        Finish033505,
        Method1428(u32),
        Method1438(u32),
        Quiesce,
    }

    struct MockServices {
        control: u32,
        init_status: NvStatus,
        c78: u32,
        fail_falcon: Option<u8>,
        fail_report: Option<u8>,
        fail_quiesce: Option<u8>,
        log: [Option<Step>; 16],
        len: usize,
        recovered: bool,
    }

    impl MockServices {
        fn new() -> Self {
            Self {
                control: 0x55,
                init_status: NvStatus::OK,
                c78: 1,
                fail_falcon: None,
                fail_report: None,
                fail_quiesce: None,
                log: [None; 16],
                len: 0,
                recovered: false,
            }
        }

        fn push(&mut self, step: Step) {
            self.log[self.len] = Some(step);
            self.len += 1;
        }

        fn steps(&self) -> &[Option<Step>] {
            &self.log[..self.len]
        }
    }

    impl Services for MockServices {
        type Unavailable = u8;

        fn read_control(&mut self) -> Result<u32, u8> {
            self.push(Step::ReadControl);
            Ok(self.control)
        }

        fn write_control(&mut self, value: u32) -> Result<(), u8> {
            self.push(Step::WriteControl(value));
            Ok(())
        }

        fn prepare_033468(&mut self) -> Result<(), u8> {
            self.push(Step::Prepare033468);
            Ok(())
        }

        fn initialize_033298(&mut self) -> Result<NvStatus, u8> {
            self.push(Step::Init033298);
            Ok(self.init_status)
        }

        fn report_init_error(&mut self, status: NvStatus) -> Result<(), u8> {
            self.push(Step::ReportInitError(status));
            if let Some(err) = self.fail_report {
                return Err(err);
            }
            Ok(())
        }

        fn falcon_027641(&mut self) -> Result<(), u8> {
            self.push(Step::Falcon027641);
            if let Some(err) = self.fail_falcon {
                return Err(err);
            }
            Ok(())
        }

        fn query_c78(&mut self) -> Result<u32, u8> {
            self.push(Step::QueryC78);
            Ok(self.c78)
        }

        fn falcon_method_80(&mut self) -> Result<(), u8> {
            self.push(Step::FalconMethod80);
            Ok(())
        }

        fn finish_033505(&mut self) -> Result<(), u8> {
            self.push(Step::Finish033505);
            Ok(())
        }

        fn method_1428(&mut self, flags: u32) -> Result<(), u8> {
            self.push(Step::Method1428(flags));
            Ok(())
        }

        fn method_1438(&mut self, flags: u32) -> Result<(), u8> {
            self.push(Step::Method1438(flags));
            Ok(())
        }

        fn quiesce_for_teardown(&mut self) -> Result<(), u8> {
            self.push(Step::Quiesce);
            if let Some(err) = self.fail_quiesce {
                return Err(err);
            }
            Ok(())
        }
    }

    #[test]
    fn run_executes_full_sequence_and_transfers_services_only_after_quiescence() {
        let mut services = MockServices::new();
        services.fail_quiesce = Some(7);
        let mut load = Load::new(
            services,
            Configuration {
                field_15ab: false,
                field_1595: false,
                field_15d3: true,
                field_15e5: true,
            },
            false,
        );
        assert_eq!(load.phase(), Phase::New);
        assert!(!load.field_1591());
        assert_eq!(load.with_recovery(|_| 1u32), None);

        assert_eq!(load.run(0x14), Ok(()));
        assert_eq!(load.phase(), Phase::Complete);
        assert!(load.field_1591());
        // Cannot run a second time after completion.
        assert_eq!(load.run(0x14), Err(Error::State));
        assert_eq!(
            load.services().steps(),
            &[
                Some(Step::ReadControl),
                Some(Step::WriteControl(0x54)),
                Some(Step::Prepare033468),
                Some(Step::Init033298),
                Some(Step::Falcon027641),
                Some(Step::QueryC78),
                Some(Step::FalconMethod80),
                Some(Step::Finish033505),
                Some(Step::Method1428(0x14)),
                Some(Step::Method1438(0x14)),
            ]
        );

        // Failed quiescence retains Load; recovery clears failure and retry returns services.
        let (mut load, err) = match load.try_into_services_after_quiescence() {
            Ok(_) => panic!("failing quiesce must retain load"),
            Err(pair) => pair,
        };
        assert_eq!(err, 7);
        assert_eq!(
            load.with_recovery(|s| {
                s.fail_quiesce = None;
                s.recovered = true;
                42u32
            }),
            Some(42)
        );
        let recovered = load
            .try_into_services_after_quiescence()
            .ok()
            .expect("quiescence retry succeeds");
        assert!(recovered.recovered);
    }

    #[test]
    fn run_respects_flag_and_configuration_skip_gates() {
        // flags bit 2 clear skips prepare_033468 and method_1428; c78 == 0 skips falcon_method_80;
        // field_15e5 == false skips method_1438.
        let mut services = MockServices::new();
        services.c78 = 0;
        let mut load = Load::new(
            services,
            Configuration {
                field_15ab: false,
                field_1595: false,
                field_15d3: true,
                field_15e5: false,
            },
            false,
        );
        assert_eq!(load.run(0), Ok(()));
        assert_eq!(
            load.services().steps(),
            &[
                Some(Step::ReadControl),
                Some(Step::WriteControl(0x54)),
                Some(Step::Init033298),
                Some(Step::Falcon027641),
                Some(Step::QueryC78),
                Some(Step::Finish033505),
            ]
        );
        let _ = load.try_into_services_after_quiescence().ok().unwrap();

        // flags bit 2 set with field_15ab = true or field_1595 = true skips prepare_033468.
        for (f_15ab, f_1595) in [(true, false), (false, true)] {
            let mut services = MockServices::new();
            services.c78 = 0;
            let mut load = Load::new(
                services,
                Configuration {
                    field_15ab: f_15ab,
                    field_1595: f_1595,
                    field_15d3: false,
                    field_15e5: false,
                },
                false,
            );
            assert_eq!(load.run(4), Ok(()));
            assert_eq!(
                load.services().steps(),
                &[
                    Some(Step::ReadControl),
                    Some(Step::WriteControl(0x54)),
                    Some(Step::Init033298),
                    Some(Step::Falcon027641),
                    Some(Step::QueryC78),
                    Some(Step::Finish033505),
                ]
            );
            let _ = load.try_into_services_after_quiescence().ok().unwrap();
        }
    }

    #[test]
    fn run_quarantines_on_executed_init_error_and_unavailable_services() {
        // Non-OK initialize_033298 reports status, quarantines, and leaves field_1591 unchanged.
        let mut services = MockServices::new();
        services.init_status = NvStatus(0x56);
        let mut load = Load::new(
            services,
            Configuration {
                field_15ab: false,
                field_1595: false,
                field_15d3: true,
                field_15e5: true,
            },
            false,
        );
        assert_eq!(load.run(4), Err(Error::Executed(NvStatus(0x56))));
        assert_eq!(load.phase(), Phase::Quarantined);
        assert!(!load.field_1591());
        assert_eq!(load.run(4), Err(Error::State));
        assert_eq!(
            load.services().steps(),
            &[
                Some(Step::ReadControl),
                Some(Step::WriteControl(0x54)),
                Some(Step::Prepare033468),
                Some(Step::Init033298),
                Some(Step::ReportInitError(NvStatus(0x56))),
            ]
        );
        // Recovery access is allowed while quarantined, and does not clear quarantine.
        assert_eq!(load.with_recovery(|s| s.control), Some(0x55));
        assert_eq!(load.phase(), Phase::Quarantined);
        assert_eq!(load.run(4), Err(Error::State));
        let _ = load.try_into_services_after_quiescence().ok().unwrap();

        // Unavailable error in report_init_error overrides Executed and quarantines.
        let mut services = MockServices::new();
        services.init_status = NvStatus(0x56);
        services.fail_report = Some(9);
        let mut load = Load::new(
            services,
            Configuration {
                field_15ab: true,
                field_1595: false,
                field_15d3: false,
                field_15e5: false,
            },
            false,
        );
        assert_eq!(load.run(0), Err(Error::Unavailable(9)));
        assert_eq!(load.phase(), Phase::Quarantined);
        assert!(!load.field_1591());
        let _ = load.try_into_services_after_quiescence().ok().unwrap();

        // Unavailable error after init (falcon_027641) stops execution and quarantines.
        let mut services = MockServices::new();
        services.fail_falcon = Some(3);
        let mut load = Load::new(
            services,
            Configuration {
                field_15ab: true,
                field_1595: false,
                field_15d3: false,
                field_15e5: false,
            },
            false,
        );
        assert_eq!(load.run(0), Err(Error::Unavailable(3)));
        assert_eq!(load.phase(), Phase::Quarantined);
        assert!(!load.field_1591());
        assert_eq!(
            load.services().steps(),
            &[
                Some(Step::ReadControl),
                Some(Step::WriteControl(0x54)),
                Some(Step::Init033298),
                Some(Step::Falcon027641),
            ]
        );
        let _ = load.try_into_services_after_quiescence().ok().unwrap();
    }
}
