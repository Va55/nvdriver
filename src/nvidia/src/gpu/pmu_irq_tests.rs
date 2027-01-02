use super::*;
use core::cell::RefCell;

extern crate std;
use std::{collections::VecDeque, format, string::String};

struct Trace<'a>(RefCell<VecDeque<&'a str>>);

impl Trace<'_> {
    fn take(&self) -> &str {
        self.0.borrow_mut().pop_front().unwrap()
    }

    fn event(&self, expected: &str) {
        assert_eq!(self.take(), expected);
    }
}

struct Registers<'a> {
    trace: &'a Trace<'a>,
    write_error: bool,
}

impl RegisterIo for Registers<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let event = self.trace.take();
        let mut parts = event.split(':');
        assert_eq!(parts.next(), Some("r"));
        assert_eq!(
            u32::from_str_radix(parts.next().unwrap(), 16).unwrap(),
            offset
        );
        Ok(u32::from_str_radix(parts.next().unwrap(), 16).unwrap())
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.trace.event(&format!("w:{offset:x}:{value:x}"));
        if self.write_error {
            return Err(NvStatus(0x55));
        }
        Ok(())
    }
}

struct Hooks<'a> {
    trace: &'a Trace<'a>,
    empty: bool,
}

impl Handlers for Hooks<'_> {
    fn service_bit_5(&mut self) -> Result<(), NvStatus> {
        self.trace.event("bit5");
        Ok(())
    }
    fn service_bit_4(&mut self) -> Result<(), NvStatus> {
        self.trace.event("bit4");
        Ok(())
    }
    fn report_mailbox_marker(&mut self) {
        self.trace.event("marker");
    }
}

impl Messages for Hooks<'_> {
    fn dispatch(&mut self) -> Result<(), Error> {
        self.trace.event("dispatch");
        Ok(())
    }
    fn queued(&mut self) -> Result<bool, NvStatus> {
        self.trace.event("empty");
        Ok(!self.empty)
    }
}

fn run_case<'a>(
    trace: &'a Trace<'a>,
    state: &mut Service,
    empty: bool,
    write_error: bool,
) -> Result<u32, Error> {
    let fixture = || Hooks { trace, empty };
    state.run(
        &mut Registers { trace, write_error },
        &mut fixture(),
        &mut fixture(),
    )
}

#[test]
fn uncertain_mailbox_write_cannot_replay_marker_or_consume_an_init() {
    let trace = Trace(RefCell::new(
        "r:10a008:40 r:10a018:40 r:10a01c:40 r:10a094:feedfeed w:10a094:0"
            .split_whitespace()
            .collect(),
    ));
    let mut state = Service::default();
    for _ in 0..2 {
        assert_eq!(
            run_case(&trace, &mut state, true, true),
            Err(Error::UncertainWrite(NvStatus(0x55)))
        );
    }
    assert!(trace.0.borrow().is_empty());
}

#[test]
fn failed_interrupt_clear_does_not_redispatch_a_consumed_message() {
    let trace = Trace(RefCell::new(
        "r:10a008:40 r:10a018:40 r:10a01c:40 r:10a094:0 dispatch w:10a004:40"
            .split_whitespace()
            .collect(),
    ));
    let mut state = Service::default();
    for _ in 0..2 {
        assert_eq!(
            run_case(&trace, &mut state, false, true),
            Err(Error::UncertainWrite(NvStatus(0x55)))
        );
    }
    assert!(trace.0.borrow().is_empty());
}

#[test]
fn pending_and_mailbox_reads_fail_closed_on_bus_loss_and_pri_errors() {
    let lost = crate::gpu::stage::GPU_IS_LOST;
    let pri_err = crate::rmapi::status::INVALID_STATE;

    for (events, expected) in [
        ("r:10a008:ffffffff", lost),
        ("r:10a008:badf5040", pri_err),
        ("r:10a008:40 r:10a018:ffffffff", lost),
        ("r:10a008:40 r:10a018:badf5040", pri_err),
        ("r:10a008:40 r:10a018:40 r:10a01c:ffffffff", lost),
        ("r:10a008:40 r:10a018:40 r:10a01c:badf5040", pri_err),
        (
            "r:10a008:40 r:10a018:40 r:10a01c:40 r:10a094:ffffffff",
            lost,
        ),
        (
            "r:10a008:40 r:10a018:40 r:10a01c:40 r:10a094:badf5040",
            pri_err,
        ),
    ] {
        let trace = Trace(RefCell::new(events.split_whitespace().collect()));
        let mut state = Service::default();
        for _ in 0..2 {
            assert_eq!(
                run_case(&trace, &mut state, true, false),
                Err(Error::Access(expected)),
                "{events}"
            );
        }
        assert!(trace.0.borrow().is_empty(), "{events}");
    }
}

#[test]
#[ignore = "requires the original GV100 inline PMU IRQ instruction transcript"]
fn compare_original_pmu_irq_service() {
    let path = std::env::var_os("NV_RS_PMU_IRQ_CLEAR_ORACLE").unwrap();
    let data: String = std::fs::read_to_string(path).unwrap();
    let mut cases = 0;
    for row in data.lines() {
        let (input, events) = row.split_once(';').unwrap();
        let mut fields = input
            .split_whitespace()
            .map(|word| u32::from_str_radix(word, 16).unwrap());
        let pending = fields.next().unwrap();
        let empty = fields.next().unwrap() != 0;
        let trace = Trace(RefCell::new(events.split_whitespace().collect()));
        assert_eq!(
            run_case(&trace, &mut Service::default(), empty, false),
            Ok(pending),
            "{row}"
        );
        assert!(trace.0.borrow().is_empty(), "{row}");
        cases += 1;
    }
    assert_eq!(cases, 144);
}
