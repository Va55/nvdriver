//! Exact Linux580 OS_TIMER services. This does not provide RM thread deadlines
//! or GPU timer access, and therefore does not itself implement timeout::Io.
unsafe extern "C" {
    fn nv_rs_clock_monotonic_ns() -> u64;
    fn nv_rs_clock_tick_resolution_ns() -> u64;
    fn nv_rs_clock_system_time(seconds: *mut u32, microseconds: *mut u32);
}
pub struct LinuxClock;
impl LinuxClock {
    pub fn system_time(&mut self) -> nv_rs_core::gpu::timer::init::SystemTime {
        let mut result = nv_rs_core::gpu::timer::init::SystemTime {
            seconds: 0,
            microseconds: 0,
        };
        // SAFETY: Both output pointers point to valid, aligned stack `u32` fields in `result`,
        // and `nv_rs_clock_system_time` writes them via `ktime_get_real_ts64` before returning.
        unsafe { nv_rs_clock_system_time(&mut result.seconds, &mut result.microseconds) };
        result
    }
    pub fn monotonic_ns(&mut self) -> u64 {
        // SAFETY: `nv_rs_clock_monotonic_ns` calls `ktime_get_ns()` with no pointer arguments or
        // lock preconditions.
        unsafe { nv_rs_clock_monotonic_ns() }
    }
    pub fn tick_resolution_ns(&mut self) -> u64 {
        // SAFETY: `nv_rs_clock_tick_resolution_ns` computes jiffy tick resolution from kernel
        // constants with no pointer arguments or lock preconditions.
        unsafe { nv_rs_clock_tick_resolution_ns() }
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;

    unsafe extern "C" {
        fn fixture_clock_stop_host_time(stop: bool);
        fn fixture_clock_advance(ns: u64);
    }

    struct ClockReset;
    impl Drop for ClockReset {
        fn drop(&mut self) {
            // SAFETY: Restores the single-threaded test fixture clock mode on exit or unwind.
            unsafe { fixture_clock_stop_host_time(false) };
        }
    }

    #[test]
    fn linux_clock_delegates_system_time_tick_resolution_and_monotonic_ns() {
        let _reset = ClockReset;
        let mut clock = LinuxClock;

        let wall = clock.system_time();
        assert_eq!(wall.seconds, 7);
        assert_eq!(wall.microseconds, 8);
        assert_eq!(clock.tick_resolution_ns(), 4_000_000);

        // SAFETY: Test binary runs with `--test-threads=1`; freezing host time makes monotonic
        // clock progression depend strictly on `fixture_clock_advance`.
        unsafe { fixture_clock_stop_host_time(true) };
        let t0 = clock.monotonic_ns();
        assert_eq!(clock.monotonic_ns(), t0);
        // SAFETY: Advances the single-threaded mock clock by a fixed delta.
        unsafe { fixture_clock_advance(12_345_678) };
        assert_eq!(clock.monotonic_ns(), t0 + 12_345_678);
    }
}
