//! The split-rail voltage limits of a GP100 from the VFE equations of its VBIOS.
//!
//! The voltage rail table names equations for the reliability, over-voltage, boot, Vmin and margin
//! limits, and the policy table names two more for the slave-minus-master delta. `vfe_eval` calculates
//! them, with the rules of NVIDIA's PMU program. This module reads no register, writes nothing and
//! chooses no voltage. The caller gives the temperature, the voltage and the fuses.
//!
//! A fuse variable without an input in [`Inputs`] is refused. The default of the VBIOS is accepted as an
//! explicit choice ([`FuseInput::Default`]): stock uses it where the fuse reads zero.

use super::gp100_perf_tables::{Vfe, MAX_VARIABLES};
use super::gp100_voltage::VoltageTables;
pub use super::vfe_eval::Refusal;
use super::vfe_eval::{self, Point, Rows};
use super::vfe_table::{Equation, Variable, EQU_QUADRATIC_FXP, NO_EQUATION, VAR_SENSED_FUSE};

/// The value of one `VAR_SENSED_FUSE` variable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FuseInput {
    /// A raw fused value read from the card, in the same width and signedness
    /// as the record's default word.
    Raw(u32),
    /// The default raw word stored in the VFE variable record.
    Default,
}

/// Inputs for one evaluation: the temperature and voltage variables plus the
/// value of every fuse variable reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inputs {
    /// Temperature in whole degrees Celsius (`VAR_SENSED_TEMP`).
    pub temp_c: i32,
    /// Voltage in microvolts (`VAR_VOLTAGE`).
    pub volt_uv: u32,
    /// Per-variable fuse inputs, indexed by VFE variable index. `None` refuses a
    /// reached `VAR_SENSED_FUSE`.
    pub fuses: [Option<FuseInput>; MAX_VARIABLES],
}

impl Inputs {
    pub const fn new(temp_c: i32, volt_uv: u32) -> Self {
        Self {
            temp_c,
            volt_uv,
            fuses: [None; MAX_VARIABLES],
        }
    }

    /// Select [`FuseInput::Default`] for every `VAR_SENSED_FUSE` variable in
    /// the table.
    pub fn with_vbios_defaults(mut self, vfe: &Vfe<'_>) -> Self {
        for (index, slot) in self.fuses.iter_mut().enumerate() {
            if vfe
                .variable(index as u8)
                .is_some_and(|variable| variable[0] == VAR_SENSED_FUSE)
            {
                *slot = Some(FuseInput::Default);
            }
        }
        self
    }
}

/// One rail's evaluated VFE limits in whole microvolts.
/// `None` means the rail table has no equation for that limit (`0xff`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RailLimits {
    pub reliability_uv: Option<Result<i64, Refusal>>,
    pub alternate_reliability_uv: Option<Result<i64, Refusal>>,
    pub over_voltage_uv: Option<Result<i64, Refusal>>,
    pub boot_uv: Option<Result<i64, Refusal>>,
    pub vmin_uv: Option<Result<i64, Refusal>>,
    pub margin_uv: Option<Result<i64, Refusal>>,
}

/// The evaluated limits of both split rails and the policy delta equations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub rails: [RailLimits; 2],
    pub delta_min_uv: Option<Result<i64, Refusal>>,
    pub delta_max_uv: Option<Result<i64, Refusal>>,
}

/// Evaluate every rail limit and policy delta that the voltage tables name.
pub fn rail_limits(vfe: &Vfe<'_>, voltage: &VoltageTables, inputs: &Inputs) -> Limits {
    let limit = |index: u8| (index != NO_EQUATION).then(|| evaluate_uv(vfe, index, inputs));
    // Known VBIOS images use the whole-number type 4 here. The PMU does not calculate it.
    let boot = |index: u8| match vfe.equation(index) {
        Some(equation) if equation[0] == EQU_QUADRATIC_FXP => Some(
            vfe_eval::boot_uv(vfe, index, |index, row| fuse(inputs, index, row)).map(i64::from),
        ),
        _ => limit(index),
    };
    let mut rails = [RailLimits {
        reliability_uv: None,
        alternate_reliability_uv: None,
        over_voltage_uv: None,
        boot_uv: None,
        vmin_uv: None,
        margin_uv: None,
    }; 2];
    for (index, rail) in voltage.rails().iter().enumerate() {
        let equations = rail.vfe_equations;
        rails[index] = RailLimits {
            reliability_uv: limit(equations[0]),
            alternate_reliability_uv: limit(equations[1]),
            over_voltage_uv: limit(equations[2]),
            boot_uv: boot(equations[3]),
            vmin_uv: limit(equations[4]),
            margin_uv: limit(equations[5]),
        };
    }
    let policy = voltage.policy;
    Limits {
        rails,
        delta_min_uv: limit(policy.delta_min_equation),
        delta_max_uv: limit(policy.delta_max_equation),
    }
}

/// Evaluate one VFE equation root in whole microvolts.
pub fn evaluate_uv(vfe: &Vfe<'_>, root: u8, inputs: &Inputs) -> Result<i64, Refusal> {
    let mut point = Point {
        uv: inputs.volt_uv,
        temp_c: inputs.temp_c,
        fuse: |index, row: &Variable| fuse(inputs, index, row),
    };
    vfe_eval::evaluate(vfe, root, &mut point).map(i64::from)
}

fn fuse(inputs: &Inputs, index: u8, row: &Variable) -> Result<i64, Refusal> {
    let input = inputs.fuses.get(usize::from(index)).copied().flatten();
    let raw = match input.ok_or(Refusal::MissingFuse(index))? {
        FuseInput::Raw(raw) => raw,
        FuseInput::Default => vfe_eval::default_raw(row),
    };
    Ok(vfe_eval::fuse_value(row, raw))
}

impl Rows for Vfe<'_> {
    fn variable(&self, index: u8) -> Option<&Variable> {
        Vfe::variable(self, index)
    }
    fn equation(&self, index: u8) -> Option<&Equation> {
        Vfe::equation(self, index)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::super::gp100_perf_tables::Thermal;
    use super::super::gp100_vbios_tables::fixture::{table, Image};
    use super::super::gp100_vbios_tables::Gp100Rom;
    use super::super::gp100_voltage as volt;
    use super::super::vfe_table::{
        EQUATION_BYTES, EQU_COMPARE, EQU_MINMAX, EQU_QUADRATIC, VARIABLE_BYTES, VAR_PRODUCT,
        VAR_SENSED_TEMP, VAR_VOLTAGE,
    };
    use super::*;

    fn variable(
        kind: u8,
        param0: [u8; 4],
        default: u32,
        scale: u32,
        offset: u32,
    ) -> [u8; VARIABLE_BYTES] {
        let mut record = [0u8; VARIABLE_BYTES];
        record[0] = kind;
        record[1..5].copy_from_slice(&f32::MIN.to_le_bytes());
        record[5..9].copy_from_slice(&f32::MAX.to_le_bytes());
        record[9..13].copy_from_slice(&param0);
        record[13..17].copy_from_slice(&default.to_le_bytes());
        record[17..21].copy_from_slice(&scale.to_le_bytes());
        record[21..25].copy_from_slice(&offset.to_le_bytes());
        record
    }

    fn base_equation(
        kind: u8,
        variable: u8,
        next: u8,
        range: [f32; 2],
        output: u8,
    ) -> [u8; EQUATION_BYTES] {
        let mut record = [0u8; EQUATION_BYTES];
        record[0] = kind;
        record[1] = variable;
        record[2] = next;
        record[3..7].copy_from_slice(&range[0].to_le_bytes());
        record[7..11].copy_from_slice(&range[1].to_le_bytes());
        record[23] = output;
        record
    }

    fn quadratic(
        variable: u8,
        next: u8,
        range: [f32; 2],
        coefficients: [f32; 3],
        output: u8,
    ) -> [u8; EQUATION_BYTES] {
        let mut record = base_equation(EQU_QUADRATIC, variable, next, range, output);
        for (index, coefficient) in coefficients.iter().enumerate() {
            record[11 + 4 * index..15 + 4 * index].copy_from_slice(&coefficient.to_le_bytes());
        }
        record
    }

    fn minmax(
        first: u8,
        second: u8,
        maximum: bool,
        next: u8,
        range: [f32; 2],
        output: u8,
    ) -> [u8; EQUATION_BYTES] {
        let mut record = base_equation(EQU_MINMAX, 0, next, range, output);
        record[11] = first;
        record[12] = second;
        record[13] = u8::from(maximum);
        record
    }

    #[allow(clippy::too_many_arguments)]
    fn compare(
        variable: u8,
        operator: u8,
        critical: f32,
        if_true: u8,
        if_false: u8,
        next: u8,
        range: [f32; 2],
        output: u8,
    ) -> [u8; EQUATION_BYTES] {
        let mut record = base_equation(EQU_COMPARE, variable, next, range, output);
        record[11..15].copy_from_slice(&critical.to_le_bytes());
        record[15] = if_true;
        record[16] = if_false;
        record[17] = operator;
        record
    }

    fn disabled() -> [u8; EQUATION_BYTES] {
        let mut record = [0u8; EQUATION_BYTES];
        record[1] = NO_EQUATION;
        record[2] = NO_EQUATION;
        record
    }

    /// Variables: temperature, a fuse with default raw 2 and 0.5 scale (value
    /// 1), voltage, the product of that fuse and the voltage, and a signed fuse
    /// with offset 100 (default raw -2 gives 98).
    fn variables() -> [[u8; VARIABLE_BYTES]; 5] {
        [
            variable(VAR_SENSED_TEMP, [0, 0x40, 0x40, 0], 0, 0, 0),
            variable(VAR_SENSED_FUSE, [7, 8, 0, 0], 2, 2048, 0),
            variable(VAR_VOLTAGE, [0; 4], 0, 0, 0),
            variable(VAR_PRODUCT, [1, 2, 0, 0], 0, 0, 0),
            variable(VAR_SENSED_FUSE, [7, 8, 0, 2], 0xffff_fffe, 4096, 100),
        ]
    }

    /// Equation indices used by `install_voltage`: 0 reliability (hi-clamped
    /// 1_068_750 at 25 C, 1_000_000 at 85 C), 1 over-voltage 1_125_000,
    /// 2 boot (the voltage input), 3 Vmin 487_500, 4 delta min 0, 5 delta max
    /// 181_250 from the fused product at 800 mV, 6 minmax, 7 compare, 8 chain,
    /// 9 quadratic_fxp, 10 disabled, 11 signed fuse.
    fn base_equations() -> [[u8; EQUATION_BYTES]; 12] {
        let voltage_range = [0.0, 1_200_000.0];
        let delta_range = [0.0, 300_000.0];
        [
            quadratic(
                0,
                NO_EQUATION,
                [0.0, 1_068_750.0],
                // The exact f32 is 1_146_093.75; .8 is its shortest round-trip
                // literal.
                [1_146_093.8, -1718.75, 0.0],
                2,
            ),
            quadratic(0, NO_EQUATION, voltage_range, [1_125_000.0, 0.0, 0.0], 2),
            quadratic(2, NO_EQUATION, voltage_range, [0.0, 1.0, 0.0], 2),
            quadratic(0, NO_EQUATION, voltage_range, [487_500.0, 0.0, 0.0], 2),
            quadratic(0, NO_EQUATION, delta_range, [0.0, 0.0, 0.0], 4),
            quadratic(3, NO_EQUATION, delta_range, [0.0, 0.2265625, 0.0], 4),
            minmax(1, 3, true, NO_EQUATION, voltage_range, 2),
            compare(0, 1, 50.0, 1, 3, NO_EQUATION, voltage_range, 2),
            quadratic(0, 1, [0.0, 2_000_000.0], [1000.0, 0.0, 0.0], 2),
            base_equation(EQU_QUADRATIC_FXP, 0, NO_EQUATION, voltage_range, 2),
            disabled(),
            quadratic(4, NO_EQUATION, [0.0, 1000.0], [0.0, 1.0, 0.0], 2),
        ]
    }

    fn install_vfe_with(image: &mut Image, equations: &[[u8; EQUATION_BYTES]]) {
        let variables = variables();
        let mut data = std::vec![
            0x30,
            7,
            0x19,
            variables.len() as u8,
            0x18,
            equations.len() as u8,
            200
        ];
        for variable in &variables {
            data.extend_from_slice(variable);
        }
        for equation in equations {
            data.extend_from_slice(equation);
        }
        let at = image.put(&data);
        image.perf_pointer(0x20, at);
    }

    fn install_vfe(image: &mut Image) {
        install_vfe_with(image, &base_equations());
    }

    fn install_voltage(image: &mut Image) {
        let mut logic = volt::tests::psv(
            volt::DOMAIN_LOGIC,
            0x0a_007f,
            487_500,
            1_200_000,
            1_200_000,
            0xff_e796,
        );
        logic[0] = volt::DEVICE_TYPE_1;
        let sram = volt::tests::psv(
            volt::DOMAIN_SRAM,
            675_000,
            300_000,
            1_300_000,
            300_000,
            1_000_000,
        );
        let devices = table(&[0x10, 4, 24, 4], &[&logic, &sram, &[0; 24], &[0; 24]]);
        let at = image.put(&devices);
        image.perf_pointer(0x6c, at);
        let rail = |reliability: u8, over_voltage: u8, boot: u8, vmin: u8| {
            let mut record = [0xffu8; 11];
            record[..4].copy_from_slice(&800_000u32.to_le_bytes());
            record[4] = reliability;
            record[6] = over_voltage;
            record[7] = 0;
            record[8] = boot;
            record[9] = vmin;
            record
        };
        let rails = table(
            &[0x10, 5, 11, 2, 1],
            &[&rail(0, 1, 2, 3), &rail(0, 1, 2, 3)],
        );
        let at = image.put(&rails);
        image.perf_pointer(0x68, at);
        let policy = table(&[0x10, 5, 9, 1, 0], &[&[2, 0, 1, 4, 5, 0x80, 0, 0, 0]]);
        let at = image.put(&policy);
        image.perf_pointer(0x70, at);
    }

    fn fixture_image() -> Image {
        let mut image = Image::new();
        super::super::gp100_perf_tables::tests::install(&mut image, 0x10);
        install_voltage(&mut image);
        install_vfe(&mut image);
        image
    }

    fn vfe_pointer(image: &Image) -> usize {
        let at = super::super::gp100_vbios_tables::fixture::PERF + 0x20;
        u32::from_le_bytes(image.rom[at..at + 4].try_into().unwrap()) as usize
    }

    fn variable_at(image: &Image, index: usize) -> usize {
        vfe_pointer(image) + 7 + index * VARIABLE_BYTES
    }

    fn equation_at(image: &Image, index: usize) -> usize {
        let base = vfe_pointer(image);
        let count = usize::from(image.rom[base + 3]);
        base + 7 + count * VARIABLE_BYTES + index * EQUATION_BYTES
    }

    fn with_tables<R>(image: &Image, f: impl FnOnce(&Vfe<'_>, &VoltageTables) -> R) -> R {
        let rom = Gp100Rom::new(&image.rom).unwrap();
        let thermal = Thermal::from_rom(&rom).unwrap();
        let vfe = Vfe::from_rom(&rom, &thermal).unwrap();
        let voltage = VoltageTables::from_rom(&rom).unwrap();
        f(&vfe, &voltage)
    }

    fn defaults(vfe: &Vfe<'_>, temp_c: i32) -> Inputs {
        Inputs::new(temp_c, 800_000).with_vbios_defaults(vfe)
    }

    #[test]
    fn gp100_vfe_rail_limits_match_known_p100_values() {
        let image = fixture_image();
        with_tables(&image, |vfe, voltage| {
            let limits = rail_limits(vfe, voltage, &defaults(vfe, 25));
            for rail in &limits.rails {
                assert_eq!(rail.reliability_uv, Some(Ok(1_068_750)));
                assert_eq!(rail.alternate_reliability_uv, None);
                assert_eq!(rail.over_voltage_uv, Some(Ok(1_125_000)));
                assert_eq!(rail.boot_uv, Some(Ok(800_000)));
                assert_eq!(rail.vmin_uv, Some(Ok(487_500)));
                assert_eq!(rail.margin_uv, None);
            }
            assert_eq!(limits.delta_min_uv, Some(Ok(0)));
            assert_eq!(limits.delta_max_uv, Some(Ok(181_250)));

            let hot = rail_limits(vfe, voltage, &defaults(vfe, 85));
            for rail in &hot.rails {
                assert_eq!(rail.reliability_uv, Some(Ok(1_000_000)));
                assert_eq!(rail.over_voltage_uv, Some(Ok(1_125_000)));
            }
            assert_eq!(hot.delta_min_uv, Some(Ok(0)));
            assert_eq!(hot.delta_max_uv, Some(Ok(181_250)));
        });
    }

    #[test]
    fn gp100_vfe_compare_minmax_chain_and_products() {
        let image = fixture_image();
        with_tables(&image, |vfe, _| {
            let inputs = defaults(vfe, 25);
            assert_eq!(evaluate_uv(vfe, 6, &inputs), Ok(1_125_000));
            assert_eq!(evaluate_uv(vfe, 7, &inputs), Ok(487_500));
            assert_eq!(evaluate_uv(vfe, 7, &defaults(vfe, 85)), Ok(1_125_000));
            assert_eq!(evaluate_uv(vfe, 8, &inputs), Ok(1_126_000));
            // The signed fuse variable: -2 * 1.0 + 100.
            assert_eq!(evaluate_uv(vfe, 11, &inputs), Ok(98));
        });

        // A minimum instead of a maximum.
        let mut low = fixture_image();
        let at = equation_at(&low, 6);
        low.rom[at + 13] = 0;
        with_tables(&low, |vfe, _| {
            assert_eq!(evaluate_uv(vfe, 6, &defaults(vfe, 25)), Ok(487_500));
        });
    }

    #[test]
    fn gp100_vfe_fuse_inputs_override_and_refuse() {
        let image = fixture_image();
        with_tables(&image, |vfe, _| {
            // No fuse input: the reliability equation still works, the fused
            // product and signed fuse refuse the missing variable.
            let empty = Inputs::new(25, 800_000);
            assert_eq!(evaluate_uv(vfe, 0, &empty), Ok(1_068_750));
            assert_eq!(evaluate_uv(vfe, 5, &empty), Err(Refusal::MissingFuse(1)));
            assert_eq!(evaluate_uv(vfe, 11, &empty), Err(Refusal::MissingFuse(4)));

            // A fuse is a whole number: raw 3 with the 0.5 scale is 1, raw 4 is 2. With 2 the delta equation
            // would give 362_500, above its range.
            for (raw, expected) in [(3, 181_250), (4, 300_000)] {
                let mut inputs = defaults(vfe, 25);
                inputs.fuses[1] = Some(FuseInput::Raw(raw));
                assert_eq!(evaluate_uv(vfe, 5, &inputs), Ok(expected));
            }

            // Raw 0xffff_ffff is -1 with the signed flag: -1 * 1 + 100.
            let mut inputs = defaults(vfe, 25);
            inputs.fuses[4] = Some(FuseInput::Raw(0xffff_ffff));
            assert_eq!(evaluate_uv(vfe, 11, &inputs), Ok(99));
        });
    }

    #[test]
    fn gp100_vfe_refuses_quadratic_fxp_and_bad_indices() {
        let image = fixture_image();
        with_tables(&image, |vfe, _| {
            let inputs = defaults(vfe, 25);
            assert_eq!(evaluate_uv(vfe, 9, &inputs), Err(Refusal::QuadraticFxp(9)));
            assert_eq!(evaluate_uv(vfe, 10, &inputs), Err(Refusal::Equation(10)));
            assert_eq!(evaluate_uv(vfe, 200, &inputs), Err(Refusal::Equation(200)));
        });
    }

    /// The boot voltage of a real P100 is an equation of type 4. Values: see `vfe_eval`'s tests.
    #[test]
    fn gp100_vfe_boot_limit_takes_the_whole_number_type() {
        let mut image = fixture_image();
        let at = equation_at(&image, 2);
        image.rom[at..at + 2].copy_from_slice(&[EQU_QUADRATIC_FXP, 1]);
        // The start program takes the range of the fuse in whole numbers.
        let range = variable_at(&image, 1) + 1;
        for (i, end) in [0.0, 4095.0f32].iter().enumerate() {
            image.rom[range + 4 * i..range + 4 * i + 4].copy_from_slice(&end.to_le_bytes());
        }
        for (i, word) in [10_000_000, 12_000_000, 19_000_000, -4300i32, 0]
            .iter()
            .enumerate()
        {
            image.rom[at + 3 + 4 * i..at + 7 + 4 * i].copy_from_slice(&word.to_le_bytes());
        }
        with_tables(&image, |vfe, voltage| {
            let mut inputs = Inputs::new(25, 800_000);
            let missing = rail_limits(vfe, voltage, &inputs).rails[0].boot_uv;
            assert_eq!(missing, Some(Err(Refusal::MissingFuse(1))));
            inputs.fuses[1] = Some(FuseInput::Raw(3400));
            for rail in rail_limits(vfe, voltage, &inputs).rails {
                assert_eq!(rail.boot_uv, Some(Ok(730_625)));
                assert_eq!(rail.over_voltage_uv, Some(Ok(1_125_000)));
            }
        });
    }

    #[test]
    fn gp100_vfe_refuses_unknown_compare_and_bad_ranges() {
        let image = fixture_image();
        let mut bad_compare = fixture_image();
        let at = equation_at(&bad_compare, 7);
        bad_compare.rom[at + 17] = 3;
        with_tables(&bad_compare, |vfe, _| {
            assert_eq!(
                evaluate_uv(vfe, 7, &defaults(vfe, 25)),
                Err(Refusal::Compare(3))
            );
        });

        // An upside-down equation range.
        let mut inverted = fixture_image();
        let at = equation_at(&inverted, 1);
        inverted.rom[at + 7..at + 11].copy_from_slice(&(-1.0f32).to_le_bytes());
        with_tables(&inverted, |vfe, _| {
            assert_eq!(
                evaluate_uv(vfe, 1, &defaults(vfe, 25)),
                Err(Refusal::Range(1))
            );
        });

        // A NaN range limit and a NaN constant.
        for (at, value) in [
            (equation_at(&image, 1) + 3, 0x7fc0_0000u32),
            (equation_at(&image, 1) + 11, 0x7fc0_0000),
        ] {
            let mut nan = fixture_image();
            nan.rom[at..at + 4].copy_from_slice(&value.to_le_bytes());
            with_tables(&nan, |vfe, _| {
                assert_eq!(
                    evaluate_uv(vfe, 1, &defaults(vfe, 25)),
                    Err(Refusal::Range(1))
                );
            });
        }

        // An unbounded f32 range still evaluates.
        let mut wide = fixture_image();
        let at = equation_at(&wide, 1);
        wide.rom[at + 3..at + 7].copy_from_slice(&f32::MIN.to_le_bytes());
        wide.rom[at + 7..at + 11].copy_from_slice(&f32::MAX.to_le_bytes());
        with_tables(&wide, |vfe, _| {
            assert_eq!(evaluate_uv(vfe, 1, &defaults(vfe, 25)), Ok(1_125_000));
        });
    }

    #[test]
    fn gp100_vfe_refuses_infinite_coefficients() {
        // Equation 12 has a linear coefficient of +inf, evaluated at temp 0, so
        // the product with the coefficient would be 0 and silently pass.
        // Equation 13 has a +inf constant.
        let mut equations = base_equations().to_vec();
        equations.push(quadratic(
            0,
            NO_EQUATION,
            [0.0, 1_200_000.0],
            [0.0, f32::INFINITY, 0.0],
            2,
        ));
        equations.push(quadratic(
            0,
            NO_EQUATION,
            [0.0, 1_200_000.0],
            [f32::INFINITY, 0.0, 0.0],
            2,
        ));
        let mut image = Image::new();
        super::super::gp100_perf_tables::tests::install(&mut image, 0x10);
        install_voltage(&mut image);
        install_vfe_with(&mut image, &equations);
        with_tables(&image, |vfe, _| {
            let inputs = Inputs::new(0, 800_000);
            assert_eq!(evaluate_uv(vfe, 12, &inputs), Err(Refusal::Range(12)));
            assert_eq!(evaluate_uv(vfe, 13, &inputs), Err(Refusal::Range(13)));
        });
    }

    #[test]
    fn gp100_vfe_compare_threshold_is_exact() {
        // 0x41c80001 is 25 plus one ulp, which fixed-point numbers would cut to 25. At
        // 25 C the temperature is below the threshold; at 26 C it is above.
        let mut equations = base_equations();
        equations[7] = compare(
            0,
            1,
            f32::from_bits(0x41c8_0001),
            1,
            3,
            NO_EQUATION,
            [0.0, 1_200_000.0],
            2,
        );
        let mut image = Image::new();
        super::super::gp100_perf_tables::tests::install(&mut image, 0x10);
        install_voltage(&mut image);
        install_vfe_with(&mut image, &equations);
        with_tables(&image, |vfe, _| {
            assert_eq!(evaluate_uv(vfe, 7, &defaults(vfe, 25)), Ok(487_500));
            assert_eq!(evaluate_uv(vfe, 7, &defaults(vfe, 26)), Ok(1_125_000));
        });
    }

    #[test]
    fn gp100_vfe_limits_large_values_and_refuses_overflow_and_work() {
        // A huge constant coefficient: the range of the equation limits it.
        let mut huge = fixture_image();
        let at = equation_at(&huge, 1);
        huge.rom[at + 11..at + 15].copy_from_slice(&f32::MAX.to_le_bytes());
        with_tables(&huge, |vfe, _| {
            assert_eq!(evaluate_uv(vfe, 1, &defaults(vfe, 25)), Ok(1_200_000));
        });
        // With a second one the sum is infinite.
        huge.rom[at + 15..at + 19].copy_from_slice(&f32::MAX.to_le_bytes());
        with_tables(&huge, |vfe, _| {
            assert_eq!(
                evaluate_uv(vfe, 1, &defaults(vfe, 25)),
                Err(Refusal::Overflow)
            );
        });

        // A large product: the end of the equation's range.
        let image = fixture_image();
        with_tables(&image, |vfe, _| {
            let mut inputs = defaults(vfe, 25);
            inputs.volt_uv = u32::MAX;
            inputs.fuses[1] = Some(FuseInput::Raw(u32::MAX));
            assert_eq!(evaluate_uv(vfe, 5, &inputs), Ok(300_000));
        });

        // Seven shared MINMAX branches double the work per level and exceed
        // the budget before the limit of eight levels.
        let mut shared = Image::new();
        super::super::gp100_perf_tables::tests::install(&mut shared, 0x10);
        install_voltage(&mut shared);
        let mut equations = base_equations().to_vec();
        let mut previous = 1u8;
        for _ in 0..7 {
            equations.push(minmax(
                previous,
                previous,
                true,
                NO_EQUATION,
                [0.0, 1_200_000.0],
                2,
            ));
            previous = (equations.len() - 1) as u8;
        }
        install_vfe_with(&mut shared, &equations);
        with_tables(&shared, |vfe, _| {
            assert_eq!(
                evaluate_uv(vfe, previous, &defaults(vfe, 25)),
                Err(Refusal::Work)
            );
        });
    }

    #[test]
    fn gp100_vfe_fuse_variable_record_is_read_at_the_right_offsets() {
        // Sanity check on the fixture's signed fuse word bytes, independent of
        // the evaluator: default raw -2, scale 4096, offset 100.
        let image = fixture_image();
        let at = variable_at(&image, 4);
        assert_eq!(image.rom[at + 12] & 2, 2);
        assert_eq!(crate::le::idx::u32(&image.rom[at..], 13), 0xffff_fffe);
        assert_eq!(crate::le::idx::u32(&image.rom[at..], 17), 4096);
        assert_eq!(crate::le::idx::u32(&image.rom[at..], 21), 100);
    }
}
