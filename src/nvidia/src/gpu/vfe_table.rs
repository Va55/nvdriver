//! The VFE 3.x voltage/frequency equation table of a VBIOS (BIT `P` + `0x20`): its header, its rows
//! and the references between them. Layouts are nvgpu's `vbios_vfe_3x_*` (`include/nvgpu/bios.h`).
//!
//! Each chip keeps its own limits, row checks and PMU serializer.

/// VFE 3.x variable types (nvgpu `VBIOS_VFE_3X_VAR_ENTRY_TYPE_*`).
pub const VAR_DISABLED: u8 = 0;
pub const VAR_FREQUENCY: u8 = 1;
pub const VAR_VOLTAGE: u8 = 2;
pub const VAR_SENSED_TEMP: u8 = 3;
pub const VAR_SENSED_FUSE: u8 = 4;
pub const VAR_PRODUCT: u8 = 5;
pub const VAR_SUM: u8 = 6;

/// VFE 3.x equation types (nvgpu `VBIOS_VFE_3X_EQU_ENTRY_TYPE_*`).
pub const EQU_DISABLED: u8 = 0;
pub const EQU_QUADRATIC: u8 = 1;
pub const EQU_MINMAX: u8 = 2;
pub const EQU_COMPARE: u8 = 3;
pub const EQU_QUADRATIC_FXP: u8 = 4;

/// The `next` byte of the last equation of a chain.
pub const NO_EQUATION: u8 = 0xff;

pub const VARIABLE_BYTES: usize = 0x19;
pub const EQUATION_BYTES: usize = 0x18;
pub const HEADER_BYTES: usize = 7;

pub type Variable = [u8; VARIABLE_BYTES];
pub type Equation = [u8; EQUATION_BYTES];

/// The rows of a table with the usual sizes.
pub struct Table<'a> {
    pub variables: &'a [Variable],
    pub equations: &'a [Equation],
    pub polling_period_ms: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Another version or row size, no rows, or more rows than the caller takes.
    Header,
    /// The rows go past the end of the data.
    Truncated,
}

/// Splits the table that starts `data`: version 3.0, a 7-byte header and packed rows.
pub fn split(data: &[u8], max_variables: usize, max_equations: usize) -> Result<Table<'_>, Fault> {
    let &[0x30, 7, 0x19, variables, 0x18, equations, polling_period_ms, ..] = data else {
        return Err(Fault::Header);
    };
    let (variables, equations) = (usize::from(variables), usize::from(equations));
    if variables == 0 || variables > max_variables || equations == 0 || equations > max_equations {
        return Err(Fault::Header);
    }
    let start = HEADER_BYTES + variables * VARIABLE_BYTES;
    let rows = |from, to| data.get(from..to).ok_or(Fault::Truncated);
    Ok(Table {
        variables: rows(HEADER_BYTES, start)?.as_chunks().0,
        equations: rows(start, start + equations * EQUATION_BYTES)?
            .as_chunks()
            .0,
        polling_period_ms,
    })
}

/// The two variables that a product or a sum reads.
pub fn variable_operands(row: &Variable) -> Option<[u8; 2]> {
    matches!(row[0], VAR_PRODUCT | VAR_SUM).then(|| [row[9], row[10]])
}

/// The variable that an equation reads itself.
pub fn equation_variable(row: &Equation) -> Option<u8> {
    matches!(row[0], EQU_QUADRATIC | EQU_COMPARE | EQU_QUADRATIC_FXP).then_some(row[1])
}

/// Where the two equations of a min/max or a compare are in a row of type `kind`.
pub const fn branch_offsets(kind: u8) -> Option<[usize; 2]> {
    match kind {
        EQU_MINMAX => Some([0x0b, 0x0c]),
        EQU_COMPARE => Some([0x0f, 0x10]),
        _ => None,
    }
}

pub fn branch_equations(row: &Equation) -> Option<[u8; 2]> {
    branch_offsets(row[0]).map(|at| at.map(|at| row[at]))
}

/// Calls `visit` for each equation that is `used`, after the ones that it refers to. `equation` gives
/// `None` past the last row. `false`: `visit` said so, a reference to a row that is not used, or a cycle.
pub fn resolve(
    equation: impl Fn(u8) -> Option<Equation>,
    used: impl Fn(&Equation) -> bool,
    mut visit: impl FnMut(usize, &Equation) -> bool,
) -> bool {
    let mut done = [false; NO_EQUATION as usize];
    loop {
        let (mut pending, mut progress) = (false, false);
        for index in 0..NO_EQUATION {
            let Some(row) = equation(index) else { break };
            let at = usize::from(index);
            if !used(&row) || done[at] {
                continue;
            }
            let is_done = |to: u8| done.get(usize::from(to)) == Some(&true);
            // A chain can end, but a branch cannot be absent.
            let chain = row[2] == NO_EQUATION || is_done(row[2]);
            let branches = branch_equations(&row).is_none_or(|to| to.into_iter().all(is_done));
            if !chain || !branches {
                pending = true;
            } else if visit(at, &row) {
                (done[at], progress) = (true, true);
            } else {
                return false;
            }
        }
        if !pending || !progress {
            return !pending;
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    fn table(variables: u8, equations: u8) -> Vec<u8> {
        let mut data = std::vec![0x30, 7, 0x19, variables, 0x18, equations, 200];
        data.resize(
            7 + usize::from(variables) * 25 + usize::from(equations) * 24,
            0,
        );
        data
    }

    #[test]
    fn a_bad_header_and_a_short_table_are_refused() {
        let good = table(2, 3);
        let rows = split(&good, 2, 3).unwrap();
        assert_eq!((rows.variables.len(), rows.equations.len()), (2, 3));
        assert_eq!(rows.polling_period_ms, 200);
        for at in [0, 1, 2, 4] {
            let mut bad = good.clone();
            bad[at] += 1;
            assert_eq!(split(&bad, 2, 3).err(), Some(Fault::Header));
        }
        for (max_variables, max_equations) in [(1, 3), (2, 2)] {
            let limited = split(&good, max_variables, max_equations);
            assert_eq!(limited.err(), Some(Fault::Header));
        }
        assert_eq!(split(&table(0, 1), 2, 3).err(), Some(Fault::Header));
        assert_eq!(split(&table(1, 0), 2, 3).err(), Some(Fault::Header));
        assert_eq!(split(&good[..6], 2, 3).err(), Some(Fault::Header));
        for end in [7, good.len() - 1] {
            assert_eq!(split(&good[..end], 2, 3).err(), Some(Fault::Truncated));
        }
    }

    fn graph(rows: &[[u8; 4]]) -> Option<Vec<usize>> {
        let rows: Vec<Equation> = rows
            .iter()
            .map(|&[kind, next, first, second]| {
                let mut row = [0; EQUATION_BYTES];
                (row[0], row[2]) = (kind, next);
                if let Some([a, b]) = branch_offsets(kind) {
                    (row[a], row[b]) = (first, second);
                }
                row
            })
            .collect();
        let mut order = Vec::new();
        resolve(
            |index| rows.get(usize::from(index)).copied(),
            |row| row[0] != EQU_DISABLED,
            |index, _| {
                order.push(index);
                true
            },
        )
        .then_some(order)
    }

    #[test]
    fn equations_are_resolved_after_the_ones_that_they_refer_to() {
        const END: u8 = NO_EQUATION;
        const Q: [u8; 4] = [EQU_QUADRATIC, END, 0, 0];
        const OFF: [u8; 4] = [EQU_DISABLED, 0, 0, 0];
        // A sparse table, with a branch and a chain that point forward.
        let sparse = [[EQU_MINMAX, 3, 2, 3], OFF, Q, Q];
        assert_eq!(graph(&sparse), Some(std::vec![2, 3, 0]));
        // Past the end, into a disabled row, a branch that is not there, and cycles through `next` and through a branch.
        for bad in [
            &[[EQU_QUADRATIC, 1, 0, 0]][..],
            &[[EQU_COMPARE, END, 0, 1], OFF],
            &[Q, [EQU_MINMAX, END, END, 0]],
            &[Q, [EQU_MINMAX, END, 0, END]],
            &[Q, [EQU_COMPARE, END, END, 0]],
            &[Q, [EQU_COMPARE, END, 0, END]],
            &[[EQU_QUADRATIC, 0, 0, 0]],
            &[[EQU_QUADRATIC, 1, 0, 0], [EQU_MINMAX, END, 0, 0]],
        ] {
            assert_eq!(graph(bad), None, "{bad:?}");
        }
    }
}
