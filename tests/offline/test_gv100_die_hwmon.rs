use std::cell::{Cell, RefCell};

use nv_rs_core::gpu::thermal_power::die_temperature_celsius;

const GPU_ID: u32 = 0x0104_00;
const ACQUISITION: u64 = 11;
const ACQUIRED_NS: u64 = 831;

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Begin(u32),
    Clock,
    Read(u32),
    Complete(u32, u64, u64, bool, i32),
    CacheHotspot(Option<i32>),
    Hotspot(u64, Option<i32>),
    Alarm(u64, Option<bool>),
}

thread_local! {
    static EVENTS: RefCell<Vec<Event>> = const { RefCell::new(Vec::new()) };
    static ADMISSION: Cell<u64> = const { Cell::new(0) };
    static ALARM_ID: Cell<u64> = const { Cell::new(0) };
    static DEVICE_ID: Cell<Result<u16, i32>> = const { Cell::new(Ok(0x1dba)) };
    static EVENT_WORDS: Cell<[Result<u32, i32>; 2]> = const { Cell::new([Ok(0); 2]) };
}

fn record(event: Event) {
    EVENTS.with_borrow_mut(|events| events.push(event));
}

struct LockedGpuRegisters(Result<u32, i32>);

impl LockedGpuRegisters {
    fn read32(&mut self, register: u32) -> Result<u32, i32> {
        record(Event::Read(register));
        match register {
            0x20798 => EVENT_WORDS.get()[0],
            0x20780 => EVENT_WORDS.get()[1],
            _ => self.0,
        }
    }

    fn device_id(&self) -> Result<u16, i32> {
        DEVICE_ID.get()
    }

    fn suspending(&self) -> bool {
        false
    }
}

mod rmapi_node {
    use nv_rs_core::gpu::thermal_power::NvTemp;

    pub fn set_live_gv100_hotspot(gpu_id: u32, acquired_ns: u64, temp: Option<NvTemp>) {
        assert_eq!((gpu_id, acquired_ns), (super::GPU_ID, super::ACQUIRED_NS));
        super::record(super::Event::CacheHotspot(temp.map(|temp| temp.0)));
    }
}

fn nv_rs_hwmon_worker_begin(gpu_id: u32, channel: HwmonChannel) -> u64 {
    match channel {
        HwmonChannel::Die => {
            record(Event::Begin(gpu_id));
            ADMISSION.get()
        }
        HwmonChannel::Hotspot => ADMISSION.get(),
        HwmonChannel::MaxAlarm => ALARM_ID.get(),
        _ => unreachable!(),
    }
}

fn nv_rs_hwmon_worker_update(
    gpu_id: u32,
    channel: HwmonChannel,
    id: u64,
    ns: u64,
    valid: bool,
    value: i64,
) {
    assert_ne!(id, 0);
    assert_eq!((gpu_id, ns), (GPU_ID, ACQUIRED_NS));
    let value = i32::try_from(value).unwrap();
    record(match channel {
        HwmonChannel::Die => Event::Complete(gpu_id, id, ns, valid, value),
        HwmonChannel::Hotspot => Event::Hotspot(id, valid.then_some(value)),
        HwmonChannel::MaxAlarm => Event::Alarm(id, valid.then_some(value != 0)),
        _ => unreachable!(),
    });
}

#[test]
fn hotspot_and_thermal1_use_only_the_verified_read_registers() {
    ADMISSION.set(11);
    ALARM_ID.set(12);
    for (enable, trigger, expected) in [
        (Ok(0x6e), Ok(0x40), Some(true)),
        (Ok(0x6e), Ok(0x390), Some(false)),
        (Ok(0x2e), Ok(0x48), Some(false)),
        (Ok(0x6e), Ok(u32::MAX), None),
        (Ok(0x6e), Ok(0xbadf_1040), None),
        (Ok(0x6e), Err(-5), None),
    ] {
        EVENT_WORDS.set([enable, trigger]);
        runtime_gv100_thermal_status(&mut LockedGpuRegisters(Ok(0x4001_fff8)), GPU_ID, true);
        assert_eq!(
            EVENTS.take(),
            [
                Event::Clock,
                Event::Read(0x20478),
                Event::CacheHotspot(Some(-8)),
                Event::Read(0x20798),
                Event::Read(0x20780),
                Event::Hotspot(11, Some(-32)),
                Event::Alarm(12, expected),
            ]
        );
    }
    EVENT_WORDS.set([Ok(u32::MAX), Ok(0x40)]);
    runtime_gv100_thermal_status(&mut LockedGpuRegisters(Ok(u32::MAX)), GPU_ID, true);
    assert_eq!(
        EVENTS.take(),
        [
            Event::Clock,
            Event::Read(0x20478),
            Event::CacheHotspot(None),
            Event::Read(0x20798),
            Event::Hotspot(11, None),
            Event::Alarm(12, None),
        ]
    );
}

#[test]
fn halt_loss_and_disabled_alarm_do_not_read_its_registers() {
    ADMISSION.set(11);
    ALARM_ID.set(12);
    for (device, live) in [(Ok(0x1dba), false), (Err(-19), true)] {
        DEVICE_ID.set(device);
        runtime_gv100_thermal_status(&mut LockedGpuRegisters(Ok(0x6000_3608)), GPU_ID, live);
        assert_eq!(
            EVENTS.take(),
            [
                Event::Clock,
                Event::CacheHotspot(None),
                Event::Hotspot(11, None),
                Event::Alarm(12, None),
            ]
        );
    }
    DEVICE_ID.set(Ok(0x1db4));
    ADMISSION.set(0);
    ALARM_ID.set(0);
    runtime_gv100_thermal_status(&mut LockedGpuRegisters(Ok(0x6000_3608)), GPU_ID, true);
    assert_eq!(
        EVENTS.take(),
        [
            Event::Clock,
            Event::Read(0x20478),
            Event::CacheHotspot(Some(54 * 256 + 8)),
        ]
    );
    DEVICE_ID.set(Ok(0x1db5));
    runtime_gv100_thermal_status(&mut LockedGpuRegisters(Ok(0x6000_3608)), GPU_ID, true);
    assert!(EVENTS.take().is_empty());
}

mod clock {
    pub struct LinuxClock;

    impl LinuxClock {
        pub fn monotonic_ns(&mut self) -> u64 {
            super::record(super::Event::Clock);
            super::ACQUIRED_NS
        }
    }
}

fn worker_events(acquisition: u64, raw: Result<u32, i32>) -> Vec<Event> {
    ADMISSION.set(acquisition);
    runtime_hwmon_die_temperature(&mut LockedGpuRegisters(raw), GPU_ID);
    EVENTS.take()
}

fn check_sample(raw: Result<u32, i32>, expected_mc: Option<i32>) {
    assert_eq!(
        worker_events(ACQUISITION, raw),
        [
            Event::Begin(GPU_ID),
            Event::Clock,
            Event::Read(0x20474),
            Event::Complete(
                GPU_ID,
                ACQUISITION,
                ACQUIRED_NS,
                expected_mc.is_some(),
                expected_mc.unwrap_or(0),
            ),
        ],
        "readback {raw:08x?}",
    );
}

#[test]
fn no_admission_does_no_mmio() {
    assert_eq!(worker_events(0, Ok(0x2000_2678)), [Event::Begin(GPU_ID)]);
}

#[test]
fn provider_five_uses_signed_fields_and_rounds_down_to_millidegrees() {
    // Signed 14-bit field from the GV100 indexed reader and the hwmon m°C floor.
    for (raw, expected) in [
        (0x2001_0000, -256_000),
        (0x2001_0008, -255_969),
        (0x2001_ffe0, -125),
        (0x2001_ffe8, -94),
        (0x2001_fff0, -63),
        (0x2001_fff8, -32),
        (0x2000_0000, 0),
        (0x2000_0008, 31),
        (0x2000_0010, 62),
        (0x2000_0018, 93),
        (0x2000_0020, 125),
        (0x2000_267f, 38_468), // Low three bits are outside the field.
        (0x4000_2678, 38_468),
        (0x6000_2678, 38_468),
        (0xa000_2678, 38_468), // Bit 31 does not select validity.
        (0x2000_fff8, 255_968),
    ] {
        check_sample(Ok(raw), Some(expected));
    }
}

#[test]
fn invalid_status_mmio_errors_and_bus_faults_publish_a_gap() {
    for raw in [
        0,
        0x8000_2678,
        0xbad0_5040,
        0xbadf_1100,
        0xbadf_5040,
        u32::MAX,
    ] {
        check_sample(Ok(raw), None);
    }
    check_sample(Err(-5), None);
}

#[test]
fn legacy_whole_degree_reader_keeps_its_register_and_bounds() {
    for (raw, expected) in [
        (0, None),
        (1, Some(1)),
        (38, Some(38)),
        (125, Some(125)),
        (126, None),
        (u32::MAX, None),
    ] {
        assert_eq!(
            die_temperature_celsius(None, |register| {
                assert_eq!(register, 0x20400);
                raw
            }),
            expected,
        );
    }
}
