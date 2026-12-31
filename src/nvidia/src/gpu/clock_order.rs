//! The safe order of a clock and voltage change: clocks down before the voltage, the voltage up before clocks.
//!
//! The chips share the order and little else. Here is the one rule a type can check: a rail is set only while the
//! running clocks fit it. Steps, checks, undo and the way back (the same order, to the saved state) are chip code.

/// Proof that the clocks fit the rail about to be set. A rail setter asks for it, and only [`set_rail`] lends it, so
/// the setter can neither be called without the check nor keep the proof for a time when the clocks are up again.
///
/// ```compile_fail
/// let _ = nv_rs_core::gpu::clock_order::ClocksFit(());
/// ```
/// ```compile_fail
/// let mut kept = None;
/// nv_rs_core::gpu::clock_order::set_rail(true, |fit| kept = Some(fit));
/// drop(kept);
/// ```
pub struct ClocksFit(());

/// Runs `set` only if `clocks_fit`: every clock reads at or below what the new rail carries, or the rail only rises.
/// The caller makes that check from readbacks; the type only makes sure that there is one. `set` writes and checks
/// the rail. Clocks go up after it, sized by what it returns.
pub fn set_rail<T>(clocks_fit: bool, set: impl FnOnce(&ClocksFit) -> T) -> Option<T> {
    clocks_fit.then(|| set(&ClocksFit(())))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One clock and one rail, in made-up units. A rail carries clocks up to its own number.
    struct Card {
        clock: u32,
        rail: u32,
        clock_sticks: bool,
        rail_sticks: bool,
    }

    impl Card {
        fn at(level: u32) -> Self {
            Self {
                clock: level,
                rail: level,
                clock_sticks: false,
                rail_sticks: false,
            }
        }

        /// Returns whether the clock reads back at `to`.
        fn set_clock(&mut self, to: u32) -> bool {
            if !self.clock_sticks {
                self.clock = to;
            }
            assert!(self.clock <= self.rail, "clock above the rail");
            self.clock == to
        }

        /// Returns the rail that reads back.
        fn write_rail(&mut self, to: u32, _: &ClocksFit) -> u32 {
            if !self.rail_sticks {
                self.rail = to;
            }
            assert!(self.clock <= self.rail, "rail below the clock");
            self.rail
        }

        /// A change in the safe order: up, down and back again are the same steps.
        fn go(&mut self, to: u32) -> bool {
            let low = self.set_clock(self.clock.min(to));
            match set_rail(low, |fit| self.write_rail(to, fit)) {
                Some(rail) => self.set_clock(to.min(rail)) && rail == to,
                None => false,
            }
        }
    }

    #[test]
    fn up_down_and_back_never_leave_the_clock_above_the_rail() {
        let mut card = Card::at(5);
        for to in [8, 3, 3, 9, 5] {
            assert!(card.go(to));
            assert_eq!((card.clock, card.rail), (to, to));
        }
    }

    #[test]
    fn a_clock_that_did_not_come_down_keeps_the_rail() {
        let mut card = Card::at(8);
        card.clock_sticks = true;
        assert!(!card.go(3));
        assert_eq!((card.clock, card.rail), (8, 8));
    }

    #[test]
    fn a_rail_that_did_not_move_raises_nothing() {
        for (to, clock) in [(8, 5), (3, 3)] {
            let mut card = Card::at(5);
            card.rail_sticks = true;
            assert!(!card.go(to));
            assert_eq!((card.clock, card.rail), (clock, 5));
        }
    }

    #[test]
    fn a_refused_step_does_not_run() {
        assert_eq!(set_rail(false, |_| panic!("the rail was set")), None::<()>);
    }
}
