use nv_rs_core::gpu::fan_cooler::{fxp16_to_hwmon_pwm, read_live_sci_fan_pwm_fxp16};
use nv_rs_core::gpu::hwmon_telemetry::{
    HwmonSample, VALID_GPC_CLK, VALID_GPU_UTIL, VALID_MEM_CLK, VALID_MEM_UTIL, VALID_TEMP,
    VALID_VOLT,
};
use nv_rs_core::gpu::pmu_pmgr::HwUtil;
use nv_rs_core::gpu::telemetry_validity::State;
use nv_rs_core::le::idx::{put_u32, u32 as word};
use nv_rs_core::rmapi::maxwell_therm::{event_temperature, MaxwellThermalLimits};
use nv_rs_core::rmapi::{gpu::GpuFacts, nvml_ctrl, status};

fn gm107(device: u16) -> GpuFacts {
    GpuFacts::new(0x1170_00a1, (u32::from(device) << 16) | 0x10de, 0, 0xa1)
}

fn gp104() -> GpuFacts {
    GpuFacts::new(0x1340_00a1, 0x1b80_10de, 0x119e_10de, 0xa1)
}

fn refresh_rm_fan(f: &mut GpuFacts, mut read: impl FnMut(u64, &mut u32) -> i32) {
    let pci = ();
    let mut nv_rs_pci_read32 = |(), offset, value: &mut u32| read(offset, value);
    /* LEGACY_FAN */
}

fn sample(f: &GpuFacts, cur_gpc_khz: Option<u32>) -> HwmonSample {
    // No die-sensor read is replayed here, so the temperature is unavailable.
    let temp_reading: Option<i32> = None;
    /* SAMPLE */
}

fn refresh_util(f: &mut GpuFacts, hw_util: Option<HwUtil>, rd: impl Fn(u64) -> u32) {
    /* UTILIZATION */
}

#[test]
fn archived_maxwell_controller_words_have_duty_independent_of_fan_presence() {
    // PR #2995, K2200 integration head 0e71d9db, active-high period 1000.
    // Reuse the pure SCI arithmetic (register selection belongs to the producer).
    let pwm =
        |cfg0, cfg1| fxp16_to_hwmon_pwm(read_live_sci_fan_pwm_fxp16(cfg0, cfg1, false).unwrap());
    assert_eq!(
        [0x12a, 0x12b, 0x12c].map(|duty| pwm(0x1a00_03e8, duty)),
        [76, 76, 77]
    );

    // PR #2995 comment 8167142740, passive M10 at f2eff4a6. Exercise the
    // reported range endpoints in ticks for period 500; no per-die duty word
    // or polarity was provided. These are raw high-time fractions.
    assert_eq!([100, 175].map(|duty| pwm(0x1800_01f4, duty)), [51, 89]);
}

#[test]
fn maxwell_rm_limits_come_from_enabled_event_words() {
    // K2200 report supplies the enable word. For M10, model only the two
    // reported enabled events because the report has no NV_THERM_USE_A word.
    for (enabled, shutdown, slowdown, temperatures) in [
        (0x268, 0x1e65, 0x260, [101, 96]),
        (0x048, 0x1e60, 0x25b, [96, 91]),
    ] {
        let limits = MaxwellThermalLimits::read(0x110, |offset| match offset {
            0x20798 => Some(enabled),
            0x2070c => Some(shutdown),
            0x20718 => Some(slowdown),
            _ => None,
        });
        for (event, temperature) in [3, 6].into_iter().zip(temperatures) {
            let mut reply = [0; 24];
            reply[0] = event;
            assert_eq!(event_temperature(limits.as_ref(), &mut reply), status::OK);
            assert_eq!(word(&reply, 4), temperature << 8);
        }
        let mut missing = [0; 24];
        missing[0] = 5;
        assert_eq!(
            event_temperature(limits.as_ref(), &mut missing),
            status::NOT_SUPPORTED
        );
    }
}

#[test]
fn rm_shared_therm_zero_requires_a_readable_enabled_controller_and_passes_board_gate() {
    use nv_rs_core::gpu::fan_cooler::{NV_THERM_PWM0_SHARED, NV_THERM_PWM1_SHARED};

    // Synthetic shared THERM words. The historical SCI words are from a different pair.
    let mut facts = gm107(0x13ba);
    facts.vbios_fan_cooler_built = Some(true);
    let mut read_shared = |period, duty, duty_rc| {
        refresh_rm_fan(&mut facts, |offset, out| match offset as u32 {
            NV_THERM_PWM0_SHARED => {
                *out = period;
                0
            }
            NV_THERM_PWM1_SHARED => {
                *out = duty;
                duty_rc
            }
            _ => panic!("unexpected PWM read {offset:#x}"),
        });
        facts.live_fan_pwm_fxp16
    };
    assert_eq!(read_shared(0x0100_00d8, 0x6c, 0), Some(0x8000));
    assert_eq!(read_shared(0x0100_00d8, 0, 0), Some(0));
    assert_eq!(read_shared(0x0000_00d8, 0, 0), None);
    assert_eq!(read_shared(0x0100_00d8, 0x6c, -5), None);

    let mut passive = gm107(0x13bd);
    passive.vbios_fan_cooler_built = Some(false);
    refresh_rm_fan(&mut passive, |offset, _| {
        panic!("passive PWM read {offset:#x}")
    });
    assert_eq!(passive.live_fan_pwm_fxp16, None);
    // A missing VBIOS verdict is permissive, distinct from a decoded no-cooler result.
    passive.vbios_fan_cooler_built = None;
    refresh_rm_fan(&mut passive, |offset, value| {
        *value = if offset == u64::from(NV_THERM_PWM0_SHARED) {
            0x0100_00d8
        } else {
            0x6c
        };
        0
    });
    assert_eq!(passive.live_fan_pwm_fxp16, Some(0x8000));
}

#[test]
fn legacy_mclk_and_voltage_seeds_can_reach_hwmon_but_failed_mclk_cannot() {
    for (mut facts, seeded_mclk_mhz, acquired_mclk_mhz, acquired_gpc_mhz) in [
        (gm107(0x13ba), 1752, 1250, 1046),
        (gp104(), 1251, 4513, 1733),
    ] {
        assert_eq!(facts.mclk_state, State::Unread);
        assert!(!facts.live_mclk_observed);
        assert!(!facts.update_live_volt_uv(None, |_| panic!("no voltage source configured")));
        let seeded = sample(&facts, None);
        // RM retains a GPC seed, whereas this hwmon publication needs a current GPC read.
        assert_ne!(facts.live_gpc_khz, 0);
        assert_eq!(seeded.valid_mask & (VALID_TEMP | VALID_GPC_CLK), 0);
        assert_eq!(
            seeded.valid_mask & (VALID_MEM_CLK | VALID_VOLT),
            VALID_MEM_CLK | VALID_VOLT
        );
        assert_eq!((seeded.mem_mhz, seeded.volt_mv), (seeded_mclk_mhz, 830));

        facts.mclk_state = State::Failed;
        assert_eq!(facts.reported_mclk_khz(), None);
        assert_eq!(sample(&facts, None).valid_mask & VALID_MEM_CLK, 0);

        // Inject recovery at the facts boundary. The GP104 values are the
        // reported clocks; the GM107 pair is synthetic.
        facts.mclk_state = State::Valid;
        facts.live_mclk_observed = true;
        facts.live_mclk_khz = acquired_mclk_mhz * 1000;
        let recovered = sample(&facts, Some(acquired_gpc_mhz * 1000));
        assert_eq!(recovered.mem_mhz, acquired_mclk_mhz);
        assert_eq!(recovered.gpc_mhz, acquired_gpc_mhz);
    }
}

#[test]
fn counter_zero_and_fallback_zero_share_the_same_legacy_hwmon_encoding() {
    let mut facts = gp104();
    let utilization_bits = VALID_GPU_UTIL | VALID_MEM_UTIL;
    let unavailable = HwmonSample::from_optional_readings(None, None, None, None, None, None);
    assert_eq!(unavailable.valid_mask & utilization_bits, 0);
    assert_eq!((facts.live_gpu_util_pct, facts.live_mem_util_pct), (0, 0));

    // Synthetic no-context snapshot: no counter sample, heuristically idle GPU,
    // and untouched memory utilization seed.
    refresh_util(&mut facts, None, |_| 0);
    let fallback = sample(&facts, None);
    assert_eq!(fallback.valid_mask & utilization_bits, utilization_bits);
    assert_eq!((fallback.gpu_util_pct, fallback.mem_util_pct), (0, 0));

    let mut counters = HwUtil {
        gpu_pct: 0,
        mem_pct: 0,
        video: Default::default(),
    };
    refresh_util(&mut facts, Some(counters), |_| {
        panic!("counter sample should bypass heuristic")
    });
    assert_eq!(sample(&facts, None), fallback);

    // A missing counter on a later tick retains the per-GPU memory percentage.
    // The GPU's busy-bit fallback smooths the prior value, independent of FB.
    counters.gpu_pct = 60;
    counters.mem_pct = 24;
    refresh_util(&mut facts, Some(counters), |_| unreachable!());
    refresh_util(&mut facts, None, |_| 0);
    let retained = sample(&facts, None);
    assert_eq!((retained.gpu_util_pct, retained.mem_util_pct), (30, 24));
}

#[test]
fn gp100_has_no_boot_voltage_and_thermal_status_omits_memory() {
    // GP100 exceptions from #2307, #710 and #2922. The temperature is synthetic.
    let mut p100 = GpuFacts::new(0x1300_00a1, 0x15f8_10de, 0, 0xa1);
    assert!(!p100.update_live_volt_uv(None, |_| panic!("GP100 has no fallback PWM read")));
    assert_eq!(sample(&p100, None).valid_mask & VALID_VOLT, 0);

    let mut info = [0; 1456];
    assert_eq!(
        nvml_ctrl::thermal_channel_info_gp100(None, &mut info),
        status::OK
    );
    assert_eq!(word(&info, 4), 3);
    assert_eq!(info[0x27], 0xff);
    let mut reply = [0; 1832];
    put_u32(&mut reply, 4, 3 | (1 << 28));
    assert_eq!(
        nvml_ctrl::thermal_channel_status_gp100(42, &mut reply),
        status::OK
    );
    assert_eq!(word(&reply, 4), 3);
    assert_eq!(word(&reply, 0x2c), 42 << 8);
    assert_eq!(word(&reply, 0x2c + 28 * 0x38), 0);
    put_u32(&mut reply, 4, 1 << 28);
    assert_eq!(
        nvml_ctrl::thermal_channel_status_gp100(42, &mut reply),
        status::OK
    );
    assert!(reply.iter().all(|&byte| byte == 0));
}
