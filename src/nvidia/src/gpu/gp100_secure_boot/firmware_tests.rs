// SPDX-License-Identifier: LicenseRef-MITNC-1.1
extern crate std;
use super::{
    super::{
        card::{
            with_start, with_start_in, Card, Wrong, BOOT_VECTOR, FB_MMU_BUFFER_SIZE, FB_MMU_CTRL,
            FB_MMU_READ, FECS, GPCCS, MMU_COPY, PMC, PMC_BITS, PMU, VOLTAGE_AT_REST, VRAM,
        },
        check_in_use,
        graphics::MAX_IMAGE_BYTES,
        memory::{CODE_BYTES, REGION_BYTES},
        stop, stop_after_failure, Stage, PMC_ENABLE,
    },
    *,
};
use crate::{
    gpu::{
        gp100_acr,
        gr_golden::FECS_METHOD_PUSH,
        legacy_hal::pre_gsp_boot::NV_PMC_ENABLE_PMU_BIT,
        pmu_level::{CLOCK_DIVIDER, CLOCK_MUX, CLOCK_PLL_COEFFICIENT, CLOCK_PLL_CONFIG},
    },
    le,
};
use std::{vec, vec::Vec};

/// Region, FECS, GPCCS: `RM_PMU_UNIT_ACR` functions 0 and 2.
const THREE_REQUESTS: [(u8, u8, u32, u8); 3] = [(10, 0, 1, 0), (10, 2, 2, 1), (10, 2, 3, 1)];

#[test]
fn the_pmu_firmware_gets_three_requests_and_runs_until_the_stop() {
    let mut card = Card::new();
    with_start(&mut card, |card, session, unload, result| {
        assert!(result.is_ok());
        assert_eq!(card.requests, THREE_REQUESTS);
        assert!(card.pmu_live && card.protected());
        let order = [
            (PMU + 0x100, 2),
            (PMU + 0x104, BOOT_VECTOR),
            (PMU + 0x130, 2),
            (PMU + 0x004, BIT_MESSAGE),
            (MSGQ_TAIL, 1),
            (0x10_a4a4, 1),
            (0x10_a4a4, 2),
            (0x10_a4a4, 3),
            (GPCCS + 0x130, 2),
            (FECS + 0x130, 2),
        ]
        .map(|write| card.position(write));
        assert!(order.is_sorted(), "{order:?}");
        assert_eq!(card.note_values(note::VOLTAGE_BEFORE), VOLTAGE_AT_REST);
        assert_eq!(card.note_values(note::PMU_FIRST_MESSAGE), [0]);
        assert_eq!(card.note_values(note::REGION_REQUEST), [0]);
        assert_eq!(card.note_values(note::BOOTSTRAP_REQUEST), [0, 0]);
        assert_eq!(card.note_values(note::REPLY_COPY), [2, 2, 2]);
        assert_eq!(card.note_values(note::PMU_BIND_REPAIRED), [0]);
        assert_eq!(card.note_values(note::PMU_ARGUMENTS_WRONG), [0]);
        assert_eq!(card.note_values(note::PMU_MESSAGES), [0, 0]);
        assert_eq!(card.note_values(note::PMU_INTERRUPTS).len(), 1);
        assert!(card.note_values(note::VOLTAGE_CHECKS)[0] > 300);

        assert_eq!(stop(card, session, Some(unload)), Ok(()));
        assert_eq!(card.requests, THREE_REQUESTS);
        assert!(!card.pmu_live && !session.distrusted());
        assert_eq!(card.note_values(note::VOLTAGE_CHANGED), []);
    });
}

#[test]
fn the_voltage_registers_are_only_read() {
    for wrong in [Wrong::Nothing, Wrong::Voltage(500), Wrong::Silent] {
        let mut card = Card::with(wrong);
        with_start(&mut card, |card, session, unload, _| {
            let _ = stop(card, session, Some(unload));
        });
        // NVIDIA's thermal, fan and voltage registers, and the clock tree.
        assert_eq!(card.writes_to(0x2_0000..0x2_1000), 0, "{wrong:?}");
        assert_eq!(card.writes_to(0x13_0000..0x13_8000), 0, "{wrong:?}");
        assert_eq!(card.writes_to(0xe000..0xf000), 0, "{wrong:?}");
        // The GPIO lines and their update trigger.
        assert_eq!(card.writes_to(0xd600..0xd700), 0, "{wrong:?}");
    }
}

#[test]
fn both_voltage_regulators_are_compared() {
    let mut card = Card::new();
    let before = voltage::before(&mut card).unwrap();
    assert_eq!(before, VOLTAGE_AT_REST);
    // The level read back from a pin and the trigger of a duty are no settings.
    card.set(0xd610, 0x7000);
    card.set(0x2_0344, 0x8000_0050);
    card.set(0x2_034c, 0x8000_003b);
    card.notes.clear();
    assert_eq!(voltage::check(&mut card, &before), Ok(()));
    assert!(card.writes.is_empty() && card.notes.is_empty());
    let lines = [0xd610, 0xd614, 0xd618, 0xd628, 0xd62c, 0xd638, 0xd67c];
    let registers = [0x2_0340, 0x2_0344, 0x2_0348, 0x2_034c]
        .into_iter()
        .chain(lines);
    for (index, register) in registers.enumerate() {
        assert_eq!(voltage::REGISTERS[index].0, register);
        let bit = if index < 4 { 1 } else { 1 << 12 };
        let value = VOLTAGE_AT_REST[index] ^ bit;
        card.writes.clear();
        card.set(register, value);
        let checked = voltage::check(&mut card, &before);
        assert_eq!(checked, Err(Error::Voltage), "{register:#x}");
        // The PMU was reset, and that is all.
        card.position((PMC_ENABLE, PMC & !NV_PMC_ENABLE_PMU_BIT));
        assert_eq!(card.get(register), value);
        card.set(register, VOLTAGE_AT_REST[index]);
        // One different answer is a change, also when the next one is as before.
        card.bad_reads = Some((register, value, 1));
        let checked = voltage::check(&mut card, &before);
        assert_eq!(checked, Err(Error::Voltage), "{register:#x}");
        assert_eq!(voltage::check(&mut card, &before), Ok(()));
    }
}

#[test]
fn a_voltage_register_that_does_not_read_is_read_once_more() {
    let mut card = Card::new();
    for (index, (register, _)) in voltage::REGISTERS.into_iter().enumerate() {
        for answer in [0xbadf_1100, u32::MAX] {
            let check = |card: &mut Card, times: usize| {
                card.writes.clear();
                card.notes.clear();
                card.bad_reads = Some((register, answer, times));
                voltage::check(card, &VOLTAGE_AT_REST)
            };
            assert_eq!(check(&mut card, 1), Ok(()));
            assert!(card.writes.is_empty() && card.notes.is_empty());

            assert_eq!(check(&mut card, 2), Err(Error::Unreadable));
            card.position((PMC_ENABLE, PMC & !NV_PMC_ENABLE_PMU_BIT));
            let mut words = VOLTAGE_AT_REST.to_vec();
            words[index] = u32::MAX;
            words.push(0);
            assert_eq!(card.note_values(note::VOLTAGE_UNREADABLE), words);
            assert_eq!(card.note_values(note::VOLTAGE_CHANGED), []);

            // The second answer differs, or another register.
            for changed in [index, (index + 1) % voltage::REGISTERS.len()] {
                let (other, _) = voltage::REGISTERS[changed];
                card.set(other, VOLTAGE_AT_REST[changed] ^ 1);
                let times = if changed == index { 1 } else { 2 };
                assert_eq!(check(&mut card, times), Err(Error::Voltage));
                assert_eq!(card.note_values(note::VOLTAGE_UNREADABLE), []);
                card.set(other, VOLTAGE_AT_REST[changed]);
            }
        }
        // The first look at the settings does the same.
        card.bad_reads = Some((register, u32::MAX, 1));
        assert_eq!(voltage::before(&mut card), Ok(VOLTAGE_AT_REST));
        card.bad_reads = Some((register, u32::MAX, 2));
        assert_eq!(voltage::before(&mut card), Err(Error::Unreadable));
    }
}

#[test]
fn an_unreadable_voltage_stops_this_card_and_is_no_change() {
    // One bad answer changes nothing.
    let mut card = Card::with(Wrong::Unreadable(500, 1));
    with_start(&mut card, |card, session, unload, result| {
        assert!(result.is_ok());
        assert_eq!(card.wrong, Wrong::Nothing);
        assert_eq!(stop(card, session, Some(unload)), Ok(()));
        assert!(!session.unreadable() && !session.distrusted());
    });
    // Two in a row, and a register that never reads again.
    for (times, failures) in [(2, 0), (usize::MAX, 1 << 7)] {
        let mut card = Card::with(Wrong::Unreadable(500, times));
        with_start(&mut card, |card, session, _, result| {
            assert_eq!(result, Err(Error::Unreadable));
            assert!(card.requests.is_empty());
            card.assert_restored();
            assert!(session.unreadable() && !session.distrusted());
            assert!(!session.still_protected());
            assert_eq!(card.note_values(note::STOP_FAILURES), [failures]);
            assert_eq!(card.note_values(note::VOLTAGE_CHANGED), []);
        });
    }
    // The same while the card is in use. A change that the teardown sees counts as ever.
    for changes in [false, true] {
        let mut card = Card::new();
        with_start(&mut card, |card, session, unload, result| {
            assert!(result.is_ok());
            card.bad_reads = Some((0xd638, 0xbadf_1100, 2));
            assert_eq!(check_in_use(card, session), Err(Error::Unreadable));
            assert!(!card.pmu_live && card.protected());
            assert!(session.unreadable() && !session.distrusted());
            card.writes.clear();
            assert_eq!(check_in_use(card, session), Ok(()));
            assert_eq!(card.writes, []);
            if changes {
                card.change_voltage();
            }
            let stopped = stop(card, session, Some(unload));
            assert_eq!(stopped.is_err(), changes);
            assert!(!card.protected() && session.unreadable());
            assert_eq!(session.distrusted(), changes);
            assert_eq!(session.voltage_changed(), changes);
        });
    }
    // The PMU of a card that answers cannot be stopped: that is no question of one bad register.
    let mut card = Card::new();
    with_start(&mut card, |card, session, _, result| {
        assert!(result.is_ok());
        card.pmu_stays_on = true;
        card.bad_reads = Some((0xd638, 0xbadf_1100, 2));
        assert_eq!(check_in_use(card, session), Err(Error::Fault));
        assert!(session.distrusted() && !session.voltage_changed());
    });
}

#[test]
fn a_card_that_is_gone_is_not_distrusted() {
    // While it is in use: seen by the caller's loop, by the teardown, or by a failed step.
    for way in 0..3 {
        let mut card = Card::new();
        with_start(&mut card, |card, session, unload, result| {
            assert!(result.is_ok());
            card.gone = true;
            if way == 0 {
                assert_eq!(check_in_use(card, session), Err(Error::Unreadable));
            }
            let stopped = if way == 2 {
                stop_after_failure(card, session, Some(unload))
            } else {
                stop(card, session, Some(unload))
            };
            assert!(stopped.is_err());
            assert!(session.unreadable() && !session.distrusted());
            assert!(session.still_protected());
            // Everything failed but nothing changed, and the PMU's reset is not held against it.
            assert_eq!(card.note_values(note::STOP_FAILURES), [0x9f]);
            assert_eq!(card.note_values(note::VOLTAGE_CHANGED), []);
        });
    }
    // During the start.
    for write in [(PMU + 0x130, 2), (FECS + 0x130, 2)] {
        let mut card = Card::new();
        card.goes_with = Some(write);
        with_start(&mut card, |card, session, _, result| {
            assert!(card.gone);
            assert_eq!(result, Err(Error::Unreadable));
            assert!(session.unreadable() && !session.distrusted());
        });
    }
}

#[test]
fn a_context_size_that_cannot_be_fails_the_start() {
    for (size, error) in [
        (0, Error::Timeout),
        (0xbadf_1100, Error::Timeout),
        (0xf00, Error::Fault),
        (MAX_IMAGE_BYTES + 0x100, Error::Fault),
        (0x4000_0000, Error::Fault),
    ] {
        let mut card = Card::new();
        card.main_image = size;
        with_start(&mut card, |card, _, _, result| {
            assert_eq!(result, Err(error), "{size:#x}");
            let failed = card.note_values(note::FAILED_STAGE);
            assert_eq!(failed, [Stage::Falcons as u32]);
            card.assert_restored();
        });
    }
    for size in [0xb_0f00, 0x15_c600, MAX_IMAGE_BYTES] {
        let mut card = Card::new();
        card.main_image = size;
        with_start(&mut card, |_, _, _, result| {
            assert_eq!(result.map(|sizes| sizes.main), Ok(size));
        });
    }
}

#[test]
fn an_unexpected_pmu_firmware_is_stopped_and_rolled_back() {
    const PMU_STAGE: Stage = Stage::PmuFirmware;
    const REQUEST_STAGE: Stage = Stage::Requests;
    for (wrong, error, stage, requests) in [
        (Wrong::NotHandedOver, Error::PmuFirmware, PMU_STAGE, 0),
        (Wrong::Arguments, Error::Fault, PMU_STAGE, 0),
        (Wrong::Silent, Error::Timeout, PMU_STAGE, 0),
        (Wrong::Garbage, Error::PmuFirmware, PMU_STAGE, 0),
        (Wrong::BadStatus, Error::PmuFirmware, PMU_STAGE, 0),
        (Wrong::NoReply(0), Error::Timeout, REQUEST_STAGE, 1),
        (Wrong::Refuses(0), Error::PmuFirmware, REQUEST_STAGE, 1),
        (Wrong::NoReply(1), Error::Timeout, REQUEST_STAGE, 2),
        (Wrong::Refuses(2), Error::PmuFirmware, REQUEST_STAGE, 3),
        (Wrong::Event(1), Error::PmuFirmware, REQUEST_STAGE, 2),
        (Wrong::Halts(1), Error::PmuFirmware, REQUEST_STAGE, 2),
    ] {
        let mut card = Card::with(wrong);
        with_start(&mut card, |card, session, unload, result| {
            assert_eq!(result, Err(error), "{wrong:?}");
            assert_eq!(card.requests, &THREE_REQUESTS[..requests], "{wrong:?}");
            card.assert_restored();
            assert!(!session.still_protected());
            let failed = card.note_values(note::FAILED_STAGE);
            assert_eq!(failed, [stage as u32], "{wrong:?}");
            assert_eq!(card.note_values(note::STOP_FAILURES), [0], "{wrong:?}");
            // Only the damaged argument block comes before the firmware starts and is not its
            // doing.
            assert_eq!(session.distrusted(), wrong != Wrong::Arguments, "{wrong:?}");
            card.writes.clear();
            assert_eq!(stop(card, session, Some(unload)), Ok(()));
            assert_eq!(card.writes, []);
        });
    }
}

#[test]
fn a_fault_word_is_no_answer_of_the_pmu() {
    let fault = 0xbadf_1100;
    let started = (PMU + 0x130, 2);
    let acknowledged = (IRQSCLR, BIT_MESSAGE);
    let forever = usize::MAX;
    for (wrong, after, register, times, error) in [
        // No message came, whatever the queue's head reads as.
        (Wrong::Silent, started, MSGQ_HEAD, forever, Error::Timeout),
        // Read for the log and then to see whether the PMU still runs.
        (Wrong::Nothing, started, CPUCTL, 2, Error::Fault),
        (Wrong::Nothing, acknowledged, MSGQ_HEAD, 1, Error::Fault),
        (Wrong::Nothing, started, BUS_FLUSH, forever, Error::Timeout),
    ] {
        let mut card = Card::with(wrong);
        card.bad_after = Some((after, (register, fault, times)));
        with_start(&mut card, |card, session, _, result| {
            assert_eq!(result, Err(error), "{register:#x}");
            card.assert_restored();
            assert!(session.distrusted());
        });
    }
    // One with the bit of a halted PMU does not end a request either.
    let mut card = Card::new();
    card.bad_after = Some(((0x10_a4a4, 1), (IRQSTAT, fault | BIT_HALT, 1)));
    with_start(&mut card, |card, _, _, result| {
        assert!(result.is_ok());
        assert_eq!(card.bad_reads, Some((IRQSTAT, fault | BIT_HALT, 0)));
    });
}

/// Nothing runs in the PMU yet, so the card is not distrusted.
#[test]
fn a_clock_that_is_not_known_ends_the_start() {
    let fault = 0xbadf_1100;
    // The multiplexer, the divider, the PLL, and how many of them are read.
    for (words, count, result) in [
        ([0, 0, 0, 0], 1, Ok(())),
        ([3, 0, 1, 0x0202], 4, Ok(())),
        // No known input, an empty one, one of another PLL, a PLL that is off or refused.
        ([0x1000_0000, 0, 0, 0], 1, Err(Error::Clock)),
        ([2, 0, 0, 0], 1, Err(Error::Clock)),
        ([0x3_0000, 0, 0, 0], 1, Err(Error::Clock)),
        ([3, 0, 0, 0x0202], 4, Err(Error::Clock)),
        ([3, 0, 1, 0x0200], 4, Err(Error::Clock)),
        ([fault, 0, 0, 0], 1, Err(Error::Fault)),
        ([3, fault, 1, 0x0202], 2, Err(Error::Fault)),
        ([3, 0, fault, 0x0202], 3, Err(Error::Fault)),
        ([3, 0, 1, fault], 4, Err(Error::Fault)),
    ] {
        let mut card = Card::new();
        let registers = [
            CLOCK_MUX,
            CLOCK_DIVIDER,
            CLOCK_PLL_CONFIG,
            CLOCK_PLL_COEFFICIENT,
        ];
        for (register, word) in registers.into_iter().zip(words) {
            card.set(register, word);
        }
        with_start(&mut card, |card, session, _, started| {
            assert_eq!(started.map(|_| ()), result, "{words:x?}");
            let noted = words.map(|word| if word == fault { u32::MAX } else { word });
            assert_eq!(card.note_values(note::PMU_CLOCK_WORDS), noted[..count]);
            let khz: &[u32] = if result.is_ok() { &[27_000] } else { &[] };
            assert_eq!(card.note_values(note::PMU_CLOCK), khz);
            assert!(!session.distrusted() && !session.unreadable());
            if result.is_err() {
                assert!(card.requests.is_empty() && !session.pmu_runs());
                card.assert_restored();
            }
        });
    }
}

#[test]
fn a_binding_the_acr_changed_is_repaired() {
    // Binding the instance block again also writes the transfer indices.
    let forgotten: [(&[u32], u32); 3] = [
        (&[PMU + 0x480], 1),
        (&[PMU + 0x480, PMU + 0xe00], 1),
        (&[PMU + 0xe10], 2),
    ];
    for (registers, repaired) in forgotten {
        let mut card = Card::new();
        card.forgotten = registers;
        with_start(&mut card, |card, _, _, result| {
            assert!(result.is_ok());
            assert_eq!(card.note_values(note::PMU_BIND_REPAIRED), [repaired]);
        });
    }
}

#[test]
fn a_card_is_distrusted_once_the_firmware_ran_and_something_failed() {
    let mut card = Card::new();
    card.fecs_answers = false;
    with_start(&mut card, |card, session, _, result| {
        assert_eq!(result, Err(Error::Timeout));
        assert!(session.distrusted() && !session.voltage_changed());
        assert_eq!(card.note_values(note::FECS_TIMEOUT), [0]);
        card.assert_restored();
    });
    // Before the firmware ran, a failure is no reason.
    let mut card = Card::new();
    card.load_mailbox = 7;
    with_start(&mut card, |_, session, _, result| {
        assert_eq!(result, Err(Error::Acr(7)));
        assert!(!session.distrusted());
    });
    // The PMU cannot be stopped.
    let mut card = Card::new();
    with_start(&mut card, |card, session, unload, result| {
        assert!(result.is_ok() && !session.distrusted());
        card.pmu_stays_on = true;
        card.writes.clear();
        assert_eq!(stop(card, session, Some(unload)), Err(Error::Fault));
        let bits = 1 << 5 | 1 << 1 | 1 << 2 | 1 << 3;
        assert_eq!(card.note_values(note::STOP_FAILURES), [bits]);
        // GR is off, but nothing of the MMU changes under the PMU.
        card.position((PMC_ENABLE, PMC_BITS & !0x1100));
        for set in [0, MMU_COPY] {
            let registers = FB_MMU_CTRL + set..FB_MMU_READ + set + 4;
            assert_eq!(card.writes_to(registers), 0);
            assert_eq!(card.get(FB_MMU_READ + set), 0x03fe_2400);
        }
        assert!(session.distrusted() && session.still_protected());
        assert!(session.pmu_runs() && session.needs_stop());
        card.pmu_stays_on = false;
        assert_eq!(stop(card, session, Some(unload)), Ok(()));
        assert!(!session.pmu_runs() && !session.needs_stop());
        card.assert_restored();
    });
}

#[test]
fn a_session_with_a_mark_or_a_running_one_is_not_started() {
    let init = |_: &mut Card| unreachable!();
    let new = Session::default;
    let distrusted = |voltage_changed| Session {
        distrusted: true,
        voltage_changed,
        ..new()
    };
    let unreadable = Session {
        unreadable: true,
        ..new()
    };
    for (mut session, error) in [
        (distrusted(false), Error::PmuFirmware),
        (distrusted(true), Error::Voltage),
        (unreadable, Error::Unreadable),
    ] {
        let mut card = Card::new();
        with_start_in(&mut card, &mut session, init, |card, _, _, result| {
            assert_eq!(result, Err(error));
            assert!(card.writes.is_empty() && card.notes.is_empty());
        });
    }
    let mut card = Card::new();
    with_start(&mut card, |card, session, _, result| {
        assert!(result.is_ok());
        card.writes.clear();
        with_start_in(card, session, init, |card, session, unload, result| {
            assert_eq!(result, Err(Error::Busy));
            assert!(card.writes.is_empty() && card.pmu_live && session.needs_stop());
            assert_eq!(stop(card, session, Some(unload)), Ok(()));
            assert!(!session.needs_stop() && !session.still_protected());
            card.assert_restored();
        });
    });
}

#[test]
fn a_failure_after_a_good_start_distrusts_the_card() {
    let mut card = Card::new();
    with_start(&mut card, |card, session, unload, result| {
        assert!(result.is_ok() && !session.distrusted());
        assert_eq!(stop_after_failure(card, session, Some(unload)), Ok(()));
        assert!(session.distrusted() && !session.still_protected());
        card.assert_restored();
    });
    // The voltage is still compared on the way out.
    let mut card = Card::new();
    with_start(&mut card, |card, session, unload, result| {
        assert!(result.is_ok());
        card.change_voltage();
        let stopped = stop_after_failure(card, session, Some(unload));
        assert_eq!(stopped, Err(Error::Voltage));
        assert!(session.distrusted());
    });
    // Nothing had started.
    let mut card = Card::new();
    let mut session = Session::default();
    assert_eq!(stop_after_failure(&mut card, &mut session, None), Ok(()));
    assert!(card.writes.is_empty() && !session.distrusted());
}

#[test]
fn firmware_that_hides_the_pmu_is_stopped_all_the_same() {
    for wrong in [Wrong::Nothing, Wrong::Voltage(500), Wrong::Silent] {
        let mut card = Card::with(wrong);
        card.pmu_hides = true;
        with_start(&mut card, |card, session, unload, result| {
            assert_eq!(result.is_ok(), wrong == Wrong::Nothing);
            assert_eq!(card.pmu_live, result.is_ok());
            assert_eq!(stop(card, session, Some(unload)), Ok(()));
            assert!(!card.pmu_live && !card.protected());
            assert!(!session.still_protected());
        });
    }
}

#[test]
fn a_voltage_change_stops_the_pmu() {
    for (wrong, stage, requests) in [
        (Wrong::Voltage(0), Stage::PmuFirmware, 0),
        (Wrong::Voltage(1900), Stage::PmuFirmware, 0),
        (Wrong::VoltageAt(0), Stage::Requests, 1),
        (Wrong::VoltageAt(2), Stage::Requests, 3),
        (Wrong::VoltageWithFecs, Stage::Falcons, 3),
    ] {
        let mut card = Card::with(wrong);
        with_start(&mut card, |card, session, _, result| {
            assert_eq!(result, Err(Error::Voltage), "{wrong:?}");
            assert_eq!(card.requests.len(), requests, "{wrong:?}");
            assert!(!card.pmu_live && !card.protected());
            assert!(!session.still_protected() && session.distrusted());
            assert!(session.voltage_changed());
            let failed = card.note_values(note::FAILED_STAGE);
            assert_eq!(failed, [stage as u32], "{wrong:?}");
            // The words as found then, and the reset that worked; again at the start and the end of
            // the teardown, since the driver leaves the changed voltage alone.
            let mut changed = VOLTAGE_AT_REST.to_vec();
            changed[3] += 1;
            changed.push(0);
            let notes = card.note_values(note::VOLTAGE_CHANGED);
            assert_eq!(notes, changed.repeat(3), "{wrong:?}");
            assert_eq!(card.note_values(note::STOP_FAILURES), [1 << 6]);
        });
    }
}

/// FECS names a context size that cannot be, and only the teardown compares the voltage again.
#[test]
fn a_voltage_change_behind_another_error_is_known() {
    let mut stays = Card::with(Wrong::VoltageWithFecs);
    // It is over once the PMU is reset.
    let mut ends = Card::new();
    ends.bad_after = Some(((FECS + 0x130, 2), (0x2_034c, 0x3c, 1)));
    for (card, comparisons) in [(&mut stays, 2), (&mut ends, 1)] {
        card.main_image = 0xf00;
        with_start(card, |card, session, _, result| {
            assert_eq!(result, Err(Error::Fault));
            assert_eq!(card.note_values(note::STOP_FAILURES), [1 << 6]);
            assert!(session.distrusted() && session.voltage_changed());
            let notes = card.note_values(note::VOLTAGE_CHANGED);
            assert_eq!(notes.len(), comparisons * 12);
        });
    }
}

/// The voltage changes while something is waited for, and is back when the answer comes.
#[test]
fn a_voltage_change_that_ends_before_the_answer_is_seen() {
    let waits = [
        ((BUS_FLUSH, 1), Stage::Requests, 0),
        ((FECS + 0x130, 2), Stage::Falcons, 3),
        ((FECS_METHOD_PUSH, 0x10), Stage::Falcons, 3),
        ((FECS_METHOD_PUSH, 0x16), Stage::Falcons, 3),
        ((FECS_METHOD_PUSH, 0x25), Stage::Falcons, 3),
    ];
    for (waited, stage, requests) in waits {
        let mut card = Card::new();
        card.answers_after = 20_000_000;
        card.blip = Some((waited, 10_000_000));
        with_start(&mut card, |card, session, _, result| {
            assert_eq!(result, Err(Error::Voltage), "{waited:x?}");
            assert_eq!(card.requests.len(), requests, "{waited:x?}");
            let failed = card.note_values(note::FAILED_STAGE);
            assert_eq!(failed, [stage as u32], "{waited:x?}");
            assert!(session.distrusted() && session.voltage_changed());
            assert!(!session.pmu_runs() && !session.still_protected());
            assert!(!card.pmu_live && !card.protected());
            assert_eq!(card.note_values(note::FECS_TIMEOUT), []);
        });
    }
    // Slow answers alone are no error.
    let mut card = Card::new();
    card.answers_after = 20_000_000;
    with_start(&mut card, |card, session, unload, result| {
        assert!(result.is_ok());
        assert_eq!(stop(card, session, Some(unload)), Ok(()));
        card.assert_restored();
    });
}

/// The first message is taken by then, and no request follows. `with_start` looks at the transport.
#[test]
fn a_voltage_change_after_the_first_message_shuts_the_transport_down() {
    let mut card = Card::new();
    card.bad_after = Some(((MSGQ_TAIL, 1), (0x2_034c, 0x3c, 1)));
    with_start(&mut card, |card, session, _, result| {
        assert_eq!(result, Err(Error::Voltage));
        assert!(card.requests.is_empty() && session.voltage_changed());
        assert_eq!(card.note_values(note::PMU_FIRST_MESSAGE), [0]);
        assert_eq!(card.note_values(note::FAILED_STAGE), [12]);
        card.assert_restored();
    });
}

/// The reset of the PMU fails after a comparison did, so the firmware runs on.
#[test]
fn a_pmu_that_was_not_stopped_is_reset_by_the_next_call() {
    // A voltage that changed for one moment, and a register that did not read.
    for (answer, times, error) in [(0x3000, 1, Error::Voltage), (0xbadf_1100, 2, Error::Fault)] {
        let mut card = Card::new();
        with_start(&mut card, |card, session, unload, result| {
            assert!(result.is_ok() && session.pmu_runs());
            card.pmu_stays_on = true;
            card.bad_reads = Some((0xd638, answer, times));
            assert_eq!(check_in_use(card, session), Err(error));
            assert!(session.pmu_runs() && card.pmu_live && session.distrusted());
            assert_eq!(check_in_use(card, session), Err(Error::Fault));
            assert!(session.pmu_runs() && card.pmu_live);
            card.pmu_stays_on = false;
            assert_eq!(check_in_use(card, session), Ok(()));
            assert!(!session.pmu_runs() && !card.pmu_live);
            assert!(card.protected() && session.distrusted());
            card.writes.clear();
            assert_eq!(check_in_use(card, session), Ok(()));
            assert_eq!(card.writes, []);
            assert_eq!(stop(card, session, Some(unload)), Ok(()));
            assert_eq!(session.voltage_changed(), error == Error::Voltage);
            card.assert_restored();
        });
    }
}

/// The card goes between two tries to reset the PMU.
#[test]
fn a_card_that_goes_after_a_change_is_unreadable_as_well() {
    let mut card = Card::new();
    with_start(&mut card, |card, session, _, result| {
        assert!(result.is_ok());
        card.pmu_stays_on = true;
        card.change_voltage();
        assert_eq!(check_in_use(card, session), Err(Error::Voltage));
        assert_eq!(check_in_use(card, session), Err(Error::Fault));
        assert!(session.pmu_runs() && !session.unreadable());
        card.gone = true;
        assert_eq!(check_in_use(card, session), Err(Error::Unreadable));
        assert!(session.pmu_runs() && session.unreadable());
        assert!(session.distrusted() && session.voltage_changed());
    });
}

/// The board refuses the unload image. That image ran after a reset that worked, so the firmware is
/// stopped although the reset before it had failed.
#[test]
fn an_unload_image_that_answers_shows_that_the_firmware_was_stopped() {
    let mut card = Card::new();
    with_start(&mut card, |card, session, unload, result| {
        assert!(result.is_ok() && session.pmu_runs());
        card.bad_reads = Some((PMC_ENABLE, 0xbadf_1100, 1));
        card.unload_mailboxes = vec![0x10];
        card.writes.clear();
        assert_eq!(stop(card, session, Some(unload)), Err(Error::Fault));
        let bits = 1 << 2 | 1 << 3 | 1 << 5;
        assert_eq!(card.note_values(note::STOP_FAILURES), [bits]);
        // GR went off before that, and the MMU's buffers went back after it.
        let order = [
            (PMC_ENABLE, PMC_BITS & !0x1100),
            (PMU + 0x100, 2),
            (FB_MMU_BUFFER_SIZE, 0x0002_0011),
        ]
        .map(|write| card.position(write));
        assert!(order.is_sorted(), "{order:?}");
        card.assert_registers_restored();
        assert_eq!(card.note_values(note::ACR_MAILBOX), [0, 0x10]);
        assert!(!session.pmu_runs() && !card.pmu_live);
        assert!(session.distrusted() && session.still_protected());
        assert_eq!(stop(card, session, Some(unload)), Ok(()));
        card.assert_restored();
    });
}

/// The flags in the replies of a real card were not seen, so this is no error.
#[test]
fn a_reply_without_a_status_is_noted() {
    for request in 0..3 {
        let mut card = Card::with(Wrong::Short(request));
        with_start(&mut card, |card, _, _, result| {
            assert!(result.is_ok());
            let mut copies = [2; 3];
            copies[request] = 1;
            assert_eq!(card.note_values(note::REPLY_COPY), copies);
        });
    }
}

#[test]
fn a_voltage_change_while_the_card_is_in_use_stops_the_pmu() {
    // Seen by the caller's loop, or only by the teardown.
    for looped in [true, false] {
        let mut card = Card::new();
        with_start(&mut card, |card, session, unload, result| {
            assert!(result.is_ok());
            card.writes.clear();
            assert_eq!(check_in_use(card, session), Ok(()));
            assert_eq!(card.writes, []);
            card.set(0xd638, 0x3000);
            if looped {
                assert_eq!(check_in_use(card, session), Err(Error::Voltage));
                assert!(!card.pmu_live && session.distrusted() && session.voltage_changed());
                assert_eq!(card.note_values(note::VOLTAGE_CHANGED).len(), 12);
                // The region is held and the falcons run until the teardown. No second reset.
                assert!(card.protected());
                assert_eq!(card.writes_to(FECS..GPCCS + 0x1000), 0);
                card.writes.clear();
                assert_eq!(check_in_use(card, session), Ok(()));
                assert_eq!(card.writes, []);
            }
            assert_eq!(stop(card, session, Some(unload)), Err(Error::Voltage));
            assert!(!card.pmu_live && !card.protected());
            assert!(session.distrusted() && session.voltage_changed());
            assert!(!session.still_protected());
            assert_eq!(card.note_values(note::STOP_FAILURES), [1 << 6]);
            // Before the release and after it.
            assert_eq!(card.note_values(note::VOLTAGE_CHANGED).len(), 24);
            assert_eq!(card.get(0xd638), 0x3000);
        });
    }
}

#[test]
fn the_boot_vector_is_the_pmu_entry_of_the_image() {
    let mut image = vec![0u8; 0x1000];
    for (index, (falcon, header)) in [(3, 0x100), (2, 0x300), (0, 0x500)].into_iter().enumerate() {
        le::set::u32(&mut image, index * 24, falcon);
        le::set::u32(&mut image, index * 24 + 4, header);
        le::set::u32(&mut image, header as usize + 208, 0x100 * falcon + 7);
    }
    le::set::u32(&mut image, 72, u32::MAX);
    assert_eq!(boot_vector(&image), Some(7));
    le::set::u32(&mut image, 48, u32::MAX);
    assert_eq!(boot_vector(&image), None);
    le::set::u32(&mut image, 48, 0);
    le::set::u32(&mut image, 52, 0xffff_ff80);
    assert_eq!(boot_vector(&image), None);
    assert_eq!(boot_vector(&[]), None);
}

/// Whether the driver's own files fit a start. Prints no content.
#[test]
#[ignore = "set NV_RS_GP100_FIRMWARE to gp100.fw and NV_RS_GP100_LINUX_FIRMWARE to nvidia/gp100"]
fn the_580_records_fit_the_start() {
    use crate::gpu::{
        firmware_pack::Pack,
        firmware_unpack::{self, Workspace},
        wpr_blob::{self, Composed, Gp100Inputs},
    };
    use std::{boxed::Box, env::var_os, fs::read, path::PathBuf};
    let bytes = read(var_os("NV_RS_GP100_FIRMWARE").unwrap()).unwrap();
    let directory = PathBuf::from(var_os("NV_RS_GP100_LINUX_FIRMWARE").unwrap());
    let boot: Vec<u8> = read(directory.join("acr/bl.bin")).unwrap();
    let pack = Pack::parse(&bytes).unwrap();
    let mut workspace = Box::new(Workspace::new());
    let mut decode = |descriptor| {
        let record = pack.descriptor(descriptor).unwrap();
        let mut output = vec![0; record.header.decoded_size as usize];
        let limits = firmware_unpack::Limits {
            max_output: output.len(),
            max_blocks: 4096,
            max_symbols: 1 << 24,
        };
        firmware_unpack::unpack(
            record.header,
            record.stored,
            &mut output,
            &mut workspace,
            limits,
        )
        .unwrap();
        output
    };

    // The ACR: the version-1 descriptor and the signature fit its data.
    let acr = [
        0x114_fb60, 0x114_fb78, 0x114_fc50, 0x114_fc68, 0x114_fc80, 0x114_fc98,
    ]
    .map(&mut decode);
    let [image, layout, production, debug, patch_location, signature_index] = &acr;
    let records = gp100_acr::LoadRecords {
        image,
        layout,
        production,
        debug,
        patch_location,
        signature_index,
    };
    let firmware = gp100_acr::AcrFirmware::from_records(&records, &boot).unwrap();
    let place = Layout::new(VRAM, &[]).unwrap();
    let mut load = vec![0; firmware.image_size()];
    let (shadow, wpr) = (place.shadow(), place.wpr());
    firmware
        .load_image_with_shadow(shadow, wpr, REGION_BYTES, false, &mut load)
        .unwrap();
    assert!(load.len() <= CODE_BYTES);

    // The region image names the PMU's entry. HWCFG is a Tesla P100's.
    let inputs = Gp100Inputs {
        region_base: wpr,
        pmu_debug_word: 0,
        pmu_hwcfg: 0x400d_40c0,
    };
    let mut region = vec![0; REGION_BYTES as usize];
    let mut scratch = vec![0; wpr_blob::gp100_scratch_bytes(&pack).unwrap()];
    let mut composed = Composed::EMPTY;
    wpr_blob::compose_gp100_into(
        &pack,
        &inputs,
        &mut Workspace::new(),
        &mut scratch,
        &mut region,
        &mut composed,
    )
    .unwrap();
    assert_eq!(composed.count, 3);
    assert!(boot_vector(&region).is_some_and(|vector| vector < 0xc000));
}

#[test]
fn refused_message_after_request_reply_fails_boot() {
    for index in [2, 0, 1] {
        let mut card = Card::with(Wrong::TrailingRefused(index));
        with_start(&mut card, |card, session, _, result| {
            assert_eq!(result, Err(Error::PmuFirmware));
            assert_eq!(
                card.note_values(note::FAILED_STAGE),
                [Stage::Requests as u32]
            );
            assert_eq!(card.requests.len(), index + 1);
            assert!(session.distrusted());
        });
    }
}
