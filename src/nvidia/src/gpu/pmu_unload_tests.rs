extern crate std;
use super::*;
use crate::gpu::pmu_fbq::{tests::message_element, MSGQ_HEAD, MSGQ_TAIL};
use crate::gpu::pmu_irq_service::tests::{deliveries, field, number, oracle, Model};
use std::{format, vec::Vec};

#[test]
fn detach_request_bytes() {
    let request = detach_request();
    assert_eq!(request.len(), 0x14);
    assert_eq!(&request[..4], &[0, 0x0f, 1, 0]);
    assert!(request[4..].iter().all(|byte| *byte == 0));
}

#[test]
fn unload_refuses_a_state_it_does_not_know() {
    let (mut model, mut transport) = Model::started(1, 1);
    let inputs = Inputs {
        kernel_state: 3,
        pmu_9a2: false,
        buffer_mapped: true,
    };
    assert_eq!(
        unload(&mut model, &mut transport, &inputs),
        Err(NOT_SUPPORTED)
    );
    assert!(model.trace.is_empty());
}

#[test]
fn engine_reset_returns_0x1b_when_reset_status_bit4_clear() {
    for status in [0u32, 0xef] {
        let mut model = Model::new(0, 0);
        let mut transport = Transport::default();
        model.reads.insert(ENGINE_RESET_STATUS, std::vec![status]);
        let inputs = Inputs {
            kernel_state: STATE_STARTED,
            pmu_9a2: false,
            buffer_mapped: true,
        };
        assert_eq!(
            unload(&mut model, &mut transport, &inputs),
            Err(RESET_NOT_ALLOWED)
        );
        assert_eq!(RESET_NOT_ALLOWED, NvStatus(0x1b));
        assert!(!model
            .trace
            .iter()
            .any(|entry| entry.starts_with("w:10a3c0:")));
        assert!(!model.trace.iter().any(|entry| entry.starts_with("vu:")));
    }
}

#[test]
fn engine_reset_runs_when_reset_status_bit4_set() {
    let mut model = Model::new(0, 0);
    let mut transport = Transport::default();
    model.reads.insert(ENGINE_RESET_STATUS, std::vec![0x10]);
    let inputs = Inputs {
        kernel_state: STATE_STARTED,
        pmu_9a2: false,
        buffer_mapped: true,
    };
    let out = unload(&mut model, &mut transport, &inputs).unwrap();
    assert_eq!(out.status, NvStatus::OK);
    assert_eq!(out.kernel_state, STATE_NONE);
    assert!(!out.detached && !out.reset);
    assert_eq!(model.trace.iter().filter(|e| *e == "w:10a3c0:1").count(), 1);
    assert_eq!(model.trace.iter().filter(|e| *e == "w:10a3c0:0").count(), 1);
    assert_eq!(
        model.trace.iter().filter(|e| *e == "r:10a3c0:0").count(),
        20
    );
    assert!(model.trace.iter().any(|e| e.starts_with("vu:5000000:")));
}

#[test]
fn unload_skips_buffer_unmap_when_buffer_not_mapped() {
    let mut model = Model::new(0, 0);
    let mut transport = Transport::default();
    let inputs = Inputs {
        kernel_state: STATE_STARTED,
        pmu_9a2: true,
        buffer_mapped: false,
    };
    let out = unload(&mut model, &mut transport, &inputs).unwrap();
    assert_eq!(out.status, NvStatus::OK);
    assert_eq!(out.kernel_state, STATE_STARTED);
    assert!(model.trace.iter().any(|e| e.starts_with("u:")));
    assert!(model.trace.iter().any(|e| e.starts_with("vu:4000000:")));
    assert!(!model.trace.iter().any(|e| e.starts_with("vu:5000000:")));
}

#[test]
fn cleanup_may_release_mappings_truth_table() {
    // Independent expected outcomes: confirmed `pmu_stopped` AND `!fan_stop_unconfirmed`
    // are both required; `!pmu_stopped` never authorizes `Space::release()`.
    for (stopped, fan_unconfirmed, want) in [
        (false, false, false),
        (false, true, false),
        (true, false, true),
        (true, true, false),
    ] {
        assert_eq!(cleanup_may_release_mappings(stopped, fan_unconfirmed), want);
    }
}

/// Pre-arming `reset_pending` before `unload` defers all three unmap hooks even when
/// `PMU_DETACH` succeeds (`detached && !reset`), preserves the deferred mask and DMA across
/// a failed ACR PMU reset (`!pmu_stopped`), and drains only once `pmu_stopped` is confirmed.
#[test]
fn pre_armed_reset_pending_defers_unmaps_until_pmu_stop_confirmed() {
    let (mut m, mut t) = Model::started(1, 1);
    let mut msg = [
        0x0f, 0x18, 0, 1, 0, 0x0f, 0x04, 0, 0, 0, 0x14, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0,
    ];
    let sum = msg
        .as_chunks::<2>()
        .0
        .iter()
        .fold(0u16, |a, w| a.wrapping_add(u16::from_le_bytes(*w)));
    msg[0xe..0x10].copy_from_slice(&0u16.wrapping_sub(sum).to_le_bytes());
    let slot1 = (pmu_fbq::MSGQ_OFFSET + pmu_fbq::MESSAGE_ELEMENT) as usize;
    m.deliveries = std::vec![(1, 2, std::vec![(slot1, msg.to_vec())])];
    m.checks = std::vec![0, 0x65];
    m.reset_pending = true;

    let inp = Inputs {
        kernel_state: STATE_INIT_DONE,
        pmu_9a2: false,
        buffer_mapped: true,
    };
    let out = unload(&mut m, &mut t, &inp).unwrap();
    let any_unmap = |m: &Model| {
        m.trace
            .iter()
            .any(|e| e.starts_with("u:") || e.starts_with("vu:"))
    };
    assert!(out.detached && !out.reset && !m.trace.iter().any(|e| e == "rst"));
    assert!(!any_unmap(&m) && m.deferred_unmaps == 0b111);

    let drain = |m: &mut Model, stopped: bool, fan_unconfirmed: bool| {
        if cleanup_may_release_mappings(stopped, fan_unconfirmed) {
            m.reset_pending = false;
            let mask = core::mem::take(&mut m.deferred_unmaps);
            let hooks: [fn(&mut Model) -> Result<(), NvStatus>; 3] =
                [Io::surface_cpu_unmap, Io::surface_unmap, Io::buffer_unmap];
            for (bit, hook) in hooks.into_iter().enumerate() {
                if mask & (1 << bit) != 0 {
                    hook(m).unwrap();
                }
            }
        }
    };
    drain(&mut m, false, true);
    drain(&mut m, false, false);
    assert!(!any_unmap(&m) && m.deferred_unmaps == 0b111);
    use crate::gpu::level_guard::{dma_release, Reach, Release};
    let reach = Reach {
        mastering_off: false,
        falcons_stopped: false,
        unmapped: false,
    };
    assert_eq!(dma_release(reach), Release::Leak);

    drain(&mut m, true, false);
    assert_eq!(m.deferred_unmaps, 0);
    let tail = &m.trace[m.trace.len() - 3..];
    assert!(
        tail[0].starts_with("u:")
            && tail[1].starts_with("vu:4000000:")
            && tail[2].starts_with("vu:5000000:")
    );
}

#[test]
fn unload_requires_a_full_clean_detach_reply() {
    for (flags, bad_checksum, firmware_status, detached) in [
        (0, 0, 0, true),
        (2, 0, 1, false),
        (0, 1, 0, false),
        (0, 0, 1, false),
    ] {
        let (mut model, mut transport) = Model::started(1, 1);
        let msg = message_element(0x0f, 0x18, 0x14, 0x0f, 4, 1, flags, 1, bad_checksum);
        let slot = (pmu_fbq::MSGQ_OFFSET + pmu_fbq::MESSAGE_ELEMENT) as usize;
        let command = (pmu_fbq::HPQ_OFFSET + pmu_fbq::REQUEST_OFFSET) as usize;
        let mut reply = detach_request();
        reply[5] = firmware_status;
        model.deliveries = std::vec![(
            1,
            2,
            std::vec![(slot, msg.to_vec()), (command, reply.to_vec())]
        )];
        let inputs = Inputs {
            kernel_state: STATE_INIT_DONE,
            pmu_9a2: false,
            buffer_mapped: true,
        };
        let out = unload(&mut model, &mut transport, &inputs).unwrap();
        assert_eq!(
            (out.detached, out.reset),
            (detached, !detached),
            "flags {flags}, checksum {bad_checksum}, firmware status {firmware_status}"
        );
        assert_eq!(model.register(MSGQ_TAIL), 2);
        assert_eq!(
            model.trace.iter().any(|line| line == "w:10a014:40"),
            detached
        );
    }
}

#[test]
fn unload_requires_a_clean_detached_event_after_wait_reply() {
    // The PMU sends DETACHED with length 0x10, which becomes 0x14 in the size field.
    for (length, event_number, bad_checksum, detached) in [
        (0x10, 2, 0, true),
        (0x10, 2, 1, false),
        (0x10, 3, 0, false),
        (8, 2, 0, false),
    ] {
        let (mut model, mut transport) = Model::started(1, 1);
        let msg = message_element(0x0f, 0x18, 0x14, 0x0f, 4, 1, 0, 1, 0);
        let mut event = message_element(
            0x0f,
            0x14,
            length,
            0x0f,
            1,
            0,
            0,
            event_number,
            bad_checksum,
        );
        if length == 8 {
            // Make the first 12 bytes sum to zero even though the declared frame omits the checksum.
            let [lo, hi] = [event[0xe], event[0xf]];
            event[8..10].copy_from_slice(&[lo, hi]);
            assert!(pmu_fbq::MessageElement::parse(&event).checksum_ok);
        }
        let slot = (pmu_fbq::MSGQ_OFFSET + pmu_fbq::MESSAGE_ELEMENT) as usize;
        let command = (pmu_fbq::HPQ_OFFSET + pmu_fbq::REQUEST_OFFSET) as usize;
        let mut reply = detach_request();
        reply[DETACH_WAIT_OFFSET] = 1;
        model.deliveries = std::vec![
            (
                1,
                2,
                std::vec![(slot, msg.to_vec()), (command, reply.to_vec())]
            ),
            (
                2,
                3,
                std::vec![(slot + pmu_fbq::MESSAGE_ELEMENT as usize, event.to_vec())]
            ),
        ];
        model.checks = std::vec![pmu_fbq::TIMEOUT.0];
        let inputs = Inputs {
            kernel_state: STATE_INIT_DONE,
            pmu_9a2: false,
            buffer_mapped: true,
        };
        let out = unload(&mut model, &mut transport, &inputs).unwrap();
        assert_eq!(
            (out.detached, out.reset),
            (detached, !detached),
            "event length {length}, number {event_number}, checksum {bad_checksum}"
        );
        assert_eq!(model.register(MSGQ_TAIL), 3);
        assert_eq!(
            model.trace.iter().any(|line| line == "w:10a014:40"),
            detached
        );
    }
}

/// Kind U of the service oracle: _nv052517rm executed.
#[test]
#[ignore = "needs NV_RS_PMU_SERVICE_ORACLE"]
fn compare_original_unload() {
    let rows = oracle("U|");
    for row in &rows {
        let label = row[1].as_str();
        let state = number(field(label, "sw").unwrap());
        let (mut model, mut transport) = if state == STATE_INIT_DONE {
            Model::started(1, 1)
        } else {
            (Model::new(0, 0), Transport::default())
        };
        model.deliveries = deliveries(field(label, "d"));
        model.checks =
            field(label, "checks").map_or(Vec::new(), |text| text.split(',').map(number).collect());
        let inputs = Inputs {
            kernel_state: state,
            pmu_9a2: field(label, "pmu") == Some("9a2=1"),
            buffer_mapped: true,
        };
        let outcome = unload(&mut model, &mut transport, &inputs).unwrap();
        assert_eq!(format!("{:x}", outcome.status.0), row[2], "{label}");
        assert_eq!(model.joined(), row[4], "{label}");
        let extra = row[3].as_str();
        assert_eq!(
            field(extra, "state").map(number),
            Some(outcome.kernel_state),
            "{label}"
        );
        assert_eq!(
            field(extra, "ready").map(number),
            Some(u32::from(transport.is_ready())),
            "{label}"
        );
        assert_eq!(
            field(extra, "f70").map(number),
            Some(u32::from(transport.detach_pending)),
            "{label}"
        );
        assert_eq!(
            field(extra, "tail").map(number),
            Some(model.register(MSGQ_TAIL))
        );
        assert_eq!(outcome.reset, row[4].contains(" rst "), "{label}");
        let _ = MSGQ_HEAD;
    }
    assert_eq!(rows.len(), 11);
}
