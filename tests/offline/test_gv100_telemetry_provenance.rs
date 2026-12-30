use nv_rs_core::gpu::{
    hbm_clock::{self, HbmCoeff, HbmSession, HbmUnlockStatus, PROFILE_GV100},
    hwmon_telemetry::{HwmonSample, VALID_GPC_CLK, VALID_MEM_CLK, VALID_VOLT},
    nafll_clock::decode_nafll_khz,
};
use nv_rs_core::rmapi::gpu::GpuFacts;

const PROVENANCE_GV100: u32 = 0x1400_00a1;
const PROVENANCE_GPC_REQUEST: u32 = 0x3020_0acc;
const PROVENANCE_GPC_CONFIG: u32 = 0xb901_001b;
const PROVENANCE_VID_PERIOD: u32 = 0xa0;
const PROVENANCE_VID_DUTY: u32 = 0x43;
const PROVENANCE_VID_UV: u32 = 718_750;
const PROVENANCE_CONFIRMED_UV: u32 = 750_000;

thread_local! {
    // Outer None means the worker never called RM during the tick.
    static PROVENANCE_PUBLISHED_VOLTAGE: std::cell::Cell<Option<Option<u32>>> =
        const { std::cell::Cell::new(None) };
    // GPU ID and whether this tick had already published telemetry.
    static PROVENANCE_VOLTAGE_INVALIDATED: std::cell::Cell<Option<(u32, bool)>> =
        const { std::cell::Cell::new(None) };
}

#[test]
fn provenance_gpc_factory_request_and_non_unit_divider() {
    let request_khz = decode_nafll_khz(PROVENANCE_GV100, PROVENANCE_GPC_REQUEST).unwrap();
    assert_eq!(request_khz, 1_290_000);

    // Archived factory config, then the same request with synthetic PLDIV=2.
    let config_div2 = 0xb902_001b;
    for (config, divided_khz, synthetic_cycles_in_1ms) in [
        (PROVENANCE_GPC_CONFIG, 1_290_000, 1_290_000),
        (config_div2, 645_000, 645_000),
    ] {
        let pldiv = (config >> 16) & 0x3f;
        assert_eq!(request_khz / pldiv, divided_khz);
        // A cycle count over 1 ms is independently supplied and reads in kHz.
        assert_eq!(synthetic_cycles_in_1ms, divided_khz);
    }
    assert_ne!(request_khz, 645_000);
    assert_eq!(decode_nafll_khz(PROVENANCE_GV100, 0xbadf_5040), None);
}

#[test]
fn provenance_gpc_slowdown_does_not_change_request_readback() {
    let request_khz = decode_nafll_khz(PROVENANCE_GV100, PROVENANCE_GPC_REQUEST);
    let (unthrottled, throttled) = (0u32, 0x0200_0002u32);
    assert_eq!(unthrottled & 0x3f, 0);
    assert_ne!(throttled & 0x3f, 0);
    // A synthetic counter sample differs with the request and PLDIV held fixed.
    // The active status word supplies no assumed arithmetic slowdown factor.
    let independent_count_khz = 430_000;
    let request_sample =
        HwmonSample::from_optional_readings(None, None, request_khz, None, None, None);
    assert_eq!(request_sample.valid_mask & VALID_GPC_CLK, VALID_GPC_CLK);
    assert_eq!(request_sample.gpc_mhz, 1290);
    assert_ne!(request_sample.gpc_mhz, independent_count_khz / 1000);
}

#[test]
fn provenance_hbm_factory_pll_readback_keeps_clock_units() {
    // Archived factory PLL coefficient words. The cycle deltas are synthetic
    // independent inputs over 1 ms, including the Tesla counter crossing wrap.
    let mask = (1u64 << 36) - 1;
    for (coeff, start, end, expected_khz, expected_hwmon_mhz) in [
        (0x0001_4102, mask - 3, 877_496u64, 877_500, 877),
        (0x0001_3f02, 100, 850_600, 850_500, 850),
    ] {
        let mut regs = Reg::default();
        regs.clocks.extend([
            (hbm_clock::PMC_BOOT_0, PROVENANCE_GV100),
            (hbm_clock::PTOP_SCAL_NUM_FBPAS, 16),
            (hbm_clock::FUSE_OPT_FBIO, 0),
        ]);
        for &site in PROFILE_GV100.sites {
            regs.clocks.insert(PROFILE_GV100.site_cfg(site), 0x29);
            regs.clocks.insert(PROFILE_GV100.site_coeff(site), coeff);
        }
        let (session, status) =
            HbmSession::begin(&mut regs, 0, |_| panic!("factory survey waited"));
        assert_eq!(status, HbmUnlockStatus::Skipped);
        assert_eq!(session.baseline, Some(HbmCoeff(coeff)));
        let pll_khz = session.current_khz;
        let counted_khz = end.wrapping_sub(start) & mask;
        assert_eq!(pll_khz, expected_khz);
        assert_eq!(counted_khz, u64::from(expected_khz));
        let sample =
            HwmonSample::from_optional_readings(None, None, None, Some(pll_khz), None, None);
        assert_eq!(sample.valid_mask & VALID_MEM_CLK, VALID_MEM_CLK);
        assert_eq!(sample.mem_mhz, expected_hwmon_mhz);

        regs.clocks
            .insert(PROFILE_GV100.site_coeff(15), coeff ^ 0x100);
        let (unknown, _) = HbmSession::begin(&mut regs, 0, |_| panic!("failed survey waited"));
        assert_eq!((unknown.baseline, unknown.current_khz), (None, 0));
    }
}

fn provenance_voltage_sample(confirmed_uv: Option<u32>, pwm: [u32; 2]) -> (u32, Option<u32>, bool) {
    let mut facts = GpuFacts::new(PROVENANCE_GV100, 0x1db1_10de, 0, 0xa1);
    let invalidate = facts.update_live_volt_uv(confirmed_uv, |reg| match reg {
        0x2_0340 => pwm[0],
        0x2_0344 => pwm[1],
        _ => panic!("unexpected VID register {reg:#x}"),
    });
    let sample = HwmonSample::default().with_volt_uv(facts.live_volt_uv);
    (
        facts.live_volt_uv,
        (sample.valid_mask & VALID_VOLT != 0).then_some(sample.volt_mv),
        invalidate,
    )
}

#[test]
fn provenance_vid_fallback_does_not_provide_sensed_voltage() {
    let mut reply = [0u8; pmu_volt::RPC_SIZE_VOLT_RAIL_GET_VOLTAGE];
    reply[0x10..0x14].copy_from_slice(&PROVENANCE_CONFIRMED_UV.to_le_bytes());
    let confirmed_uv = pmu_volt::parse_volt_rail_get_voltage_reply(&reply);
    assert_eq!(confirmed_uv, PROVENANCE_CONFIRMED_UV);
    let settled = [PROVENANCE_VID_PERIOD, PROVENANCE_VID_DUTY];
    assert_eq!(
        provenance_voltage_sample(Some(confirmed_uv), settled),
        (PROVENANCE_CONFIRMED_UV, Some(750), false)
    );
    assert_eq!(
        provenance_voltage_sample(None, settled),
        (PROVENANCE_VID_UV, Some(718), false)
    );
    assert_eq!(
        provenance_voltage_sample(None, [u32::MAX; 2]),
        (0, None, true)
    );
    assert_eq!(
        provenance_voltage_sample(None, [PROVENANCE_VID_PERIOD, 0x8000_0043]),
        (0, None, false)
    );
    // The reply supplies voltageuV and the fallback supplies a VID setting.
    // Neither input supplies a separately identified ADC-sensed field.
}

fn provenance_capture_tick(io: &mut PmuIo<'_, '_>, run: &mut Runtime) -> Option<u32> {
    PROVENANCE_PUBLISHED_VOLTAGE.set(None);
    PROVENANCE_VOLTAGE_INVALIDATED.set(None);
    tick_once(io, run);
    PROVENANCE_PUBLISHED_VOLTAGE
        .take()
        .expect("no worker telemetry publication")
}

fn provenance_check_halt_publication(path: &str, published_uv: Option<u32>) {
    let settled = [PROVENANCE_VID_PERIOD, PROVENANCE_VID_DUTY];
    let invalid = [u32::MAX; 2];
    let actual = (
        provenance_voltage_sample(published_uv, settled),
        provenance_voltage_sample(published_uv, invalid),
    );
    let fresh = ((PROVENANCE_VID_UV, Some(718), false), (0, None, true));
    println!(
        "{path}: worker confirmed={published_uv:?}, settled/invalid VID publication={actual:?}"
    );
    assert_eq!(
        actual, fresh,
        "{path}: stale PMU confirmation survived halt"
    );
    assert_eq!(
        provenance_voltage_sample(published_uv, [PROVENANCE_VID_PERIOD, 0x8000_0043]),
        (0, None, false),
        "{path}: pending VID supplies no new sample"
    );
}

#[test]
fn provenance_voltage_at_halt_during_queue_service() {
    for (cpuctl, halted) in [
        (0, false),
        (u32::MAX, false),
        (0xbad0_0010, false),
        (0x10, true),
    ] {
        runtime_case(693_750, |io| {
            let mut run = started(io, PROVENANCE_CONFIRMED_UV);
            *io.state.status_shape.borrow_mut() = None;
            assert_eq!(
                provenance_capture_tick(io, &mut run),
                Some(PROVENANCE_CONFIRMED_UV)
            );
            enqueue_limit_messages(io);
            io.next_ack_error = Some(pmu_fbq::INVALID_STATE);
            io.registers.cpuctl.set(cpuctl);
            let published = provenance_capture_tick(io, &mut run);
            assert_eq!(io.state.transport.borrow().is_falcon_halted(), halted);
            assert_eq!(
                PROVENANCE_VOLTAGE_INVALIDATED.take(),
                halted.then_some((0, false)),
                "CPUCTL {cpuctl:#x}"
            );
            if halted {
                assert!(!run.p0_state.pmu_volt_loaded);
                assert_eq!(run.tick_aux.live_volt_uv, None);
                provenance_check_halt_publication("halt on queue service, same tick", published);
            } else {
                assert_eq!(
                    published,
                    Some(PROVENANCE_CONFIRMED_UV),
                    "CPUCTL {cpuctl:#x}"
                );
            }
        });
    }
}

#[test]
fn provenance_voltage_at_halt_detected_after_publication() {
    with_running_fan(|io| {
        clock::NS.set(0);
        io.sync_pwm = true;
        io.set_synced_uv(693_750);
        let mut run = started(io, PROVENANCE_CONFIRMED_UV);
        seconds(io, &mut run, 1);
        assert!(run.p0_state.pmu_volt_loaded);
        io.halt_on_fan_status = true;
        for _ in 0..8 {
            let before_detection = provenance_capture_tick(io, &mut run);
            if io.state.transport.borrow().is_falcon_halted() {
                assert_eq!(before_detection, Some(PROVENANCE_CONFIRMED_UV));
                assert!(!run.p0_state.pmu_volt_loaded);
                assert_eq!(run.tick_aux.live_volt_uv, None);
                assert_eq!(PROVENANCE_VOLTAGE_INVALIDATED.take(), Some((0, true)));
                assert!(pmu_handle_halted_cpuctl(io, 0, 0x10));
                assert_eq!(PROVENANCE_VOLTAGE_INVALIDATED.take(), None);
                let after_detection = provenance_capture_tick(io, &mut run);
                provenance_check_halt_publication("halt on fan query, next tick", after_detection);
                return;
            }
        }
        panic!("the late fan query never recorded the scripted halt");
    });
}
