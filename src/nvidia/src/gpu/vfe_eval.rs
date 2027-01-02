//! The evaluator of the VFE 3.x voltage/frequency equations of a VBIOS (PERF table `0x20`), for
//! GP100, GP102 to GP108 and GV100.
//!
//! Stock gives the table to the PMU and the PMU calculates. This is the same calculation on the CPU,
//! with the rules of NVIDIA's PMU programs (580.178.04: GP100 `0x15700`, GP102 to GP108 `0x1fb2c`, GV100
//! `0x1bf6a`, the same code in all three). It reads no register, writes nothing and chooses no voltage.
//! The rules, read in that code and tested against it offline:
//!
//! - All numbers are `f32` ([`Scalar`]).
//! - A variable is limited to its range, also a product or a sum. Equal limits are its value.
//! - A fuse is `(raw * scale >> 12) + offset` in whole numbers ([`fuse_value`]).
//! - A quadratic is `(c2 * x + c1) * x + c0`, in this order.
//! - An equation is limited to its range. Then the equations that its `next` byte names are added one
//!   after the other. The sum is not limited again.
//! - The answer is the whole part of the sum.
//!
//! Where the PMU stops, this refuses. Stock divergence SD-5563: it also refuses what no known table has
//! and the PMU would calculate: a range that is upside down, a coefficient or a value that is no finite
//! number, and an answer of `2^31` or more, or `-2^31` or less. [`boot_uv`] and [`fuse_in_range`] also
//! refuse a variable range that is not finite or outside `i32`.
//!
//! Equation type 4 has another calculator, [`boot_uv`].

use super::vfe_table::{
    Equation, Variable, EQU_COMPARE, EQU_DISABLED, EQU_MINMAX, EQU_QUADRATIC, EQU_QUADRATIC_FXP,
    NO_EQUATION, VAR_PRODUCT, VAR_SENSED_FUSE, VAR_SENSED_TEMP, VAR_SUM, VAR_VOLTAGE,
};
use crate::binary32::Scalar;
use crate::le::idx::u32 as word;

/// Equations inside equations. The PMU stops at the ninth.
const MAX_EQUATION_LEVELS: u32 = 8;
/// Variables inside variables. The known tables need fewer.
const MAX_VARIABLE_LEVELS: u32 = 8;
/// Equations and variables that one evaluation may use. The known tables need 54 at most.
const MAX_WORK: u32 = 256;
/// `2^31`: the whole part of an answer is an `i32`.
const ANSWER_LIMIT: Scalar = Scalar::from_bits((127 + 31) << 23);

/// Why a VFE equation or variable could not be evaluated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The variable is not in the table.
    Variable(u8),
    /// Variable type not evaluated.
    VariableType(u8),
    /// The equation is not in the table or disabled.
    Equation(u8),
    /// Equation type not evaluated.
    EquationType(u8),
    /// An equation of type 4 (`EQU_QUADRATIC_FXP`) where the PMU calculates: it stops there too.
    /// Only [`boot_uv`] takes this type, and only as a single equation.
    QuadraticFxp(u8),
    /// There is no input for this fuse variable.
    MissingFuse(u8),
    /// The operator of a compare is not 0 (equal), 1 (at least) or 2 (greater than).
    Compare(u8),
    /// A coefficient is NaN or infinite, or a range is upside down or has a NaN. The index is the one
    /// of the equation, also if the range is the one of its variable. Also a variable range that is not
    /// finite or outside `i32` where [`boot_uv`] or [`fuse_in_range`] take it in whole numbers.
    Range(u8),
    /// A value is too large for an `f32`, or the answer is too large for an `i32`.
    Overflow,
    /// Too many levels, or too many equations and variables.
    Work,
}

/// The raw rows of a VFE table.
pub trait Rows {
    fn variable(&self, index: u8) -> Option<&Variable>;
    fn equation(&self, index: u8) -> Option<&Equation>;
}

/// The inputs of an evaluation.
pub struct Point<F> {
    pub uv: u32,
    /// Whole degrees Celsius.
    pub temp_c: i32,
    /// The value of a fuse variable, given its index and its row.
    pub fuse: F,
}

/// The value of a fuse variable from a raw word: the one of the fuse, or [`default_raw`].
pub fn fuse_value(row: &Variable, raw: u32) -> i64 {
    let raw = if row[12] & 2 != 0 {
        i64::from(raw as i32)
    } else {
        i64::from(raw)
    };
    ((raw * i64::from(word(row, 17) as i32)) >> 12) + i64::from(word(row, 21) as i32)
}

/// The raw word that the VBIOS has for a card without this fuse.
pub fn default_raw(row: &Variable) -> u32 {
    word(row, 13)
}

/// `value` in the range that the two `f32` at `at` give.
fn within(row: &[u8], at: usize, value: Scalar, equation: u8) -> Result<Scalar, Refusal> {
    let (low, high) = range(row, at, equation)?;
    finite(if value < low {
        low
    } else if value > high {
        high
    } else {
        value
    })
}

fn range(row: &[u8], at: usize, equation: u8) -> Result<(Scalar, Scalar), Refusal> {
    let low = Scalar::from_bits(word(row, at));
    let high = Scalar::from_bits(word(row, at + 4));
    // Also false for a NaN.
    if low <= high {
        Ok((low, high))
    } else {
        Err(Refusal::Range(equation))
    }
}

fn finite(value: Scalar) -> Result<Scalar, Refusal> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(Refusal::Overflow)
    }
}

/// Whether the curve uses `value` as it is, and the whole number that it uses.
pub fn fuse_in_range(row: &Variable, value: i64) -> Result<(bool, i32), Refusal> {
    whole_range(row, NO_EQUATION)?;
    let value = Scalar::from(value);
    let used = within(row, 1, value, NO_EQUATION)?;
    Ok((used == value, used.trunc()))
}

/// The range of a variable in whole numbers. Both ends must be finite and fit an `i32`.
fn whole_range(row: &Variable, equation: u8) -> Result<(i32, i32), Refusal> {
    let (low, high) = range(row, 1, equation)?;
    if low >= Scalar::from(i64::from(i32::MIN)) && high < ANSWER_LIMIT {
        Ok((low.trunc(), high.trunc()))
    } else {
        Err(Refusal::Range(equation))
    }
}

/// The whole part of equation `root` and its chain: MHz or uV, as the equation says.
pub fn evaluate<R, F>(rows: &R, root: u8, point: &mut Point<F>) -> Result<i32, Refusal>
where
    R: Rows,
    F: FnMut(u8, &Variable) -> Result<i64, Refusal>,
{
    let mut evaluation = Evaluation {
        rows,
        point,
        work: MAX_WORK,
    };
    let answer = evaluation.equation(root, 1)?;
    if answer.abs() < ANSWER_LIMIT {
        Ok(answer.trunc())
    } else {
        Err(Refusal::Overflow)
    }
}

/// The boot voltage in uV that equation `root`, of type 4, gives, before the step of the regulator.
///
/// The VBIOS's own start program makes this calculation (BIT 'p' application 4: GP100 `0x79f`, GV100
/// `0x9fe`), not the PMU program of the driver. It has a small table with the same rows. The numbers
/// are whole: range and `c0` in 1/16 uV, and
/// `uV = limit(c0 + c1 * x + (c2 * x * x >> 8)) >> 4`, where `x` is the speed fuse.
pub fn boot_uv<R, F>(rows: &R, root: u8, mut fuse: F) -> Result<u32, Refusal>
where
    R: Rows,
    F: FnMut(u8, &Variable) -> Result<i64, Refusal>,
{
    let equation = rows.equation(root).ok_or(Refusal::Equation(root))?;
    if equation[0] != EQU_QUADRATIC_FXP {
        return Err(Refusal::EquationType(equation[0]));
    }
    if equation[2] != NO_EQUATION {
        return Err(Refusal::QuadraticFxp(root));
    }
    let index = equation[1];
    let variable = rows.variable(index).ok_or(Refusal::Variable(index))?;
    if variable[0] != VAR_SENSED_FUSE {
        return Err(Refusal::VariableType(variable[0]));
    }
    let (low, high) = whole_range(variable, root)?;
    let x = fuse(index, variable)?
        .max(i64::from(low))
        .min(i64::from(high));
    let part = |at: usize| i64::from(word(equation, at) as i32);
    let (low, high) = (part(3), part(7));
    if low < 0 || low > high {
        return Err(Refusal::Range(root));
    }
    let square = (x * x).checked_mul(part(19)).ok_or(Refusal::Overflow)?;
    let value = part(11) + part(15) * x + (square >> 8);
    // The start program adds in 32 bits and would go on with a wrong number.
    let value = i64::from(i32::try_from(value).map_err(|_| Refusal::Overflow)?);
    Ok((value.max(low).min(high) >> 4) as u32)
}

struct Evaluation<'a, R, F> {
    rows: &'a R,
    point: &'a mut Point<F>,
    work: u32,
}

impl<R, F> Evaluation<'_, R, F>
where
    R: Rows,
    F: FnMut(u8, &Variable) -> Result<i64, Refusal>,
{
    fn count(&mut self) -> Result<(), Refusal> {
        self.work = self.work.checked_sub(1).ok_or(Refusal::Work)?;
        Ok(())
    }

    /// Variable `index`, for `equation`.
    fn variable(&mut self, index: u8, level: u32, equation: u8) -> Result<Scalar, Refusal> {
        self.count()?;
        if level > MAX_VARIABLE_LEVELS {
            return Err(Refusal::Work);
        }
        let rows = self.rows;
        let row = rows.variable(index).ok_or(Refusal::Variable(index))?;
        let (low, high) = range(row, 1, equation)?;
        if low == high {
            return finite(low);
        }
        let value = match row[0] {
            VAR_VOLTAGE => Scalar::from(self.point.uv),
            VAR_SENSED_TEMP => Scalar::from(i64::from(self.point.temp_c)),
            VAR_SENSED_FUSE => Scalar::from((self.point.fuse)(index, row)?),
            kind @ (VAR_PRODUCT | VAR_SUM) => {
                let first = self.variable(row[9], level + 1, equation)?;
                let second = self.variable(row[10], level + 1, equation)?;
                finite(if kind == VAR_PRODUCT {
                    first * second
                } else {
                    first + second
                })?
            }
            other => return Err(Refusal::VariableType(other)),
        };
        within(row, 1, value, equation)
    }

    /// Equation `index` and its chain.
    fn equation(&mut self, index: u8, level: u32) -> Result<Scalar, Refusal> {
        if level > MAX_EQUATION_LEVELS {
            return Err(Refusal::Work);
        }
        let mut sum = None;
        let mut next = index;
        loop {
            let value = self.single(next, level)?;
            let total = match sum {
                None => value,
                Some(sum) => finite(sum + value)?,
            };
            let rows = self.rows;
            match rows.equation(next).map(|row| row[2]) {
                Some(NO_EQUATION) | None => return Ok(total),
                Some(chained) => next = chained,
            }
            sum = Some(total);
        }
    }

    /// Equation `index` without its chain.
    fn single(&mut self, index: u8, level: u32) -> Result<Scalar, Refusal> {
        self.count()?;
        let rows = self.rows;
        let row = rows.equation(index).ok_or(Refusal::Equation(index))?;
        let float = |at: usize| {
            let value = Scalar::from_bits(word(row, at));
            if value.is_finite() {
                Ok(value)
            } else {
                Err(Refusal::Range(index))
            }
        };
        let value = match row[0] {
            EQU_DISABLED => return Err(Refusal::Equation(index)),
            EQU_QUADRATIC => {
                let (c0, c1, c2) = (float(11)?, float(15)?, float(19)?);
                let x = self.variable(row[1], 1, index)?;
                finite((c2 * x + c1) * x + c0)?
            }
            EQU_MINMAX => {
                let first = self.equation(row[11], level + 1)?;
                let second = self.equation(row[12], level + 1)?;
                if (first < second) == (row[13] & 1 != 0) {
                    second
                } else {
                    first
                }
            }
            EQU_COMPARE => {
                let threshold = float(11)?;
                let x = self.variable(row[1], 1, index)?;
                let holds = match row[17] & 0xf {
                    0 => x == threshold,
                    1 => x >= threshold,
                    2 => x > threshold,
                    other => return Err(Refusal::Compare(other)),
                };
                self.equation(if holds { row[15] } else { row[16] }, level + 1)?
            }
            EQU_QUADRATIC_FXP => return Err(Refusal::QuadraticFxp(index)),
            other => return Err(Refusal::EquationType(other)),
        };
        within(row, 3, value, index)
    }
}

#[cfg(test)]
#[path = "vfe_eval_tests.rs"]
mod tests;
