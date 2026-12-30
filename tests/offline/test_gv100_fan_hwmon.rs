#[cfg(test)]
mod gv100_fan_hwmon {
    use super::*;

    #[test]
    fn quadro_current_duty_and_measured_rpm_vary_independently() {
        with_running_fan(|io| {
            // Keep requested PWM, corrected actual PWM, target RPM, and last RPM
            // at the distinct values from fan_row, even when the fan stops.
            for (current, rpm, pwm1) in [
                (0x4000u32, 1320, 64),
                (0xc000, 1320, 191),
                (0xc000, 1840, 191),
                (0xc000, 0, 191),
                (0, 1840, 0),
                (0x1_0000, 1840, 255),
            ] {
                io.fan_row = fan_row(2, rpm);
                io.fan_row[0x10..0x14].copy_from_slice(&current.to_le_bytes());
                let before = fan_queries(io);
                runtime_pmu_fan_status(io);
                assert_eq!(fan_queries(io), before + 1);
                assert_eq!(
                    HWMON_FAN.get(),
                    Some((3, pwm1, rpm)),
                    "{current:#x} and {rpm} RPM"
                );
            }
        });
    }

    #[test]
    fn quadro_failed_cooler_reply_supplies_neither_field() {
        // The reply fails even though the scripted firmware wrote a row.
        // A clean response without a type-2 row also gives no sample.
        for (mode, kind, error) in [(Mode::Fw(1), 2, 0x56), (Mode::AutoReply, 0, 0x85)] {
            with_running_fan(|io| {
                io.fan_row = fan_row(2, 1320);
                runtime_pmu_fan_status(io);
                assert_eq!(HWMON_FAN.get(), Some((3, 76, 1320)));

                io.mode = mode;
                io.fan_row = fan_row(kind, 1840);
                runtime_pmu_fan_status(io);
                assert_eq!(
                    io.state.fan.borrow().as_ref().unwrap().status,
                    Some(Err(error))
                );
                assert_eq!(HWMON_FAN.get(), Some((0, 0, 0)));

                io.mode = Mode::AutoReply;
                io.fan_row = fan_row(2, 0);
                runtime_pmu_fan_status(io);
                assert_eq!(HWMON_FAN.get(), Some((3, 76, 0)));
            });
        }
    }

    #[test]
    fn passive_tesla_rom_blocks_fan_reads_and_publication() {
        for fan_source in [0, 0x1900_03e8, u32::MAX] {
            // Model a passive ROM using the shared v1 table layout. Clear the
            // cooler and policy types and remove the PWM GPIO from the DCB.
            let mut image = PmuVbios::with_fan();
            (image.0[0x204], image.0[0x304], image.0[0x37c]) = (0, 0, 0xff);
            with_fan_image(Some(image), |io| {
                io.registers.fan_source = fan_source;
                HWMON_FAN.set(None);
                assert!(runtime_pmu_fan_start(io));
                assert!(runtime_pmu_fan_on_active(io));
                runtime_pmu_fan_status(io);
                teardown_gv100_pmu_fan(io);
                assert!(io.state.fan.borrow().is_none());
                assert_eq!(io.registers.fan_reads, 0, "fan source {fan_source:#x}");
                assert!(io.posts.is_empty(), "fan source {fan_source:#x}");
                assert_eq!(HWMON_FAN.get(), None, "fan source {fan_source:#x}");
            });
        }
    }
}
