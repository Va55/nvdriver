// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! The settings of the board's two voltage regulators, which are read and compared while the PMU's
//! firmware runs. Nothing here writes them.
use super::{note, pmu, read_twice, Error, Host};
use crate::gpu::gp100_voltage::{GPIO_LINE_BASE, VID_PWM_CHANNEL_STRIDE, VID_PWM_PERIOD_BASE};

/// The fields of a GPIO line that set its pin: special function, mode, output, output enable and
/// inverted output. Bit 14 is the level read back. Nouveau's `nvkm/subdev/gpio/gf119.c`
/// (Linux v6.8, MIT) uses bits 14 to 12 and 7 to 0. Bit 15 and the names are from envytools'
/// `PGPIO.GPIO`, as in `gp100_voltage`.
const LINE_SETTING: u32 = 0xb0df;
/// The duty of a PWM channel, without bit 31. Nouveau sets that bit with each duty it writes
/// (`gk104_volt_set` in `nvkm/subdev/volt/gk104.c`, Linux v6.8, MIT). In our recording of a P100
/// PCIe 16 GB it was all that changed when a test of ours wrote the same duty again.
const PWM_DUTY: u32 = 0x7fff_ffff;

const fn period(channel: u32) -> (u32, u32) {
    let register = VID_PWM_PERIOD_BASE + channel * VID_PWM_CHANNEL_STRIDE;
    (register, u32::MAX)
}

const fn duty(channel: u32) -> (u32, u32) {
    (period(channel).0 + 4, PWM_DUTY)
}

const fn line(number: u32) -> (u32, u32) {
    (GPIO_LINE_BASE + number * 4, LINE_SETTING)
}

/// The registers with the bits that are compared: the two PWM channels of one regulator, and the
/// seven GPIO lines that carry the voltage code of the other.
pub const REGISTERS: [(u32, u32); 11] = [
    period(0),
    duty(0),
    period(1),
    duty(1),
    line(0),
    line(1),
    line(2),
    line(6),
    line(7),
    line(10),
    line(27),
];

pub type Voltage = [u32; REGISTERS.len()];

/// Stands for a register that does not read. None can read as this, see [`read_twice`].
const UNREADABLE: u32 = u32::MAX;

fn words<H: Host>(host: &mut H) -> Voltage {
    REGISTERS.map(|(register, compared)| {
        read_twice(host, register).map_or(UNREADABLE, |value| value & compared)
    })
}

fn note_words<H: Host>(host: &mut H, code: u32, words: &Voltage) {
    for word in words {
        host.note(code, *word);
    }
}

/// The settings before the PMU's firmware runs.
pub fn before<H: Host>(host: &mut H) -> Result<Voltage, Error> {
    let words = words(host);
    if words.contains(&UNREADABLE) {
        note_words(host, note::VOLTAGE_UNREADABLE, &words);
        return Err(Error::Unreadable);
    }
    note_words(host, note::VOLTAGE_BEFORE, &words);
    Ok(words)
}

/// Stops the PMU when a register no longer reads as in `before`. One different answer is enough:
/// only a register that did not read at all is read again. When one does not read the second time
/// either and no other one differs, the PMU is stopped as well, but the error is
/// `Error::Unreadable`, or that of the PMU's reset. The registers themselves are left alone.
///
/// Behind the error is how that reset of the PMU went.
#[inline(never)]
pub fn compare<H: Host>(host: &mut H, before: &Voltage) -> Result<(), (Error, Result<(), Error>)> {
    let now = words(host);
    let pairs = || now.iter().zip(before);
    // `now == *before` may become a call of `memcmp`, which the kernel object cannot make.
    if pairs().fold(0, |bits, (now, before)| bits | (now ^ before)) == 0 {
        return Ok(());
    }
    let changed = pairs().any(|(now, before)| now != before && *now != UNREADABLE);
    let code = if changed {
        note::VOLTAGE_CHANGED
    } else {
        note::VOLTAGE_UNREADABLE
    };
    let stopped = pmu::stop_firmware(host);
    note_words(host, code, &now);
    let errno = stopped.map_or_else(Error::errno, |()| 0);
    host.note(code, errno as u32);
    let error = if changed {
        Error::Voltage
    } else {
        stopped.err().unwrap_or(Error::Unreadable)
    };
    Err((error, stopped))
}

/// [`compare`] for a caller that stops the PMU anyway after an error.
pub fn check<H: Host>(host: &mut H, before: &Voltage) -> Result<(), Error> {
    compare(host, before).map_err(|(error, _)| error)
}

/// The library's [`wait`](super::wait) with a [`check`] in each pass that has no answer yet. So a
/// change that is over before the answer comes is seen, and an answer that is there at once costs
/// no further read.
pub fn wait<H: Host>(
    host: &mut H,
    before: &Voltage,
    mut answer: impl FnMut(&mut H) -> Result<Option<u32>, Error>,
) -> Result<u32, Error> {
    super::wait(host, |host| {
        let value = answer(host)?;
        if value.is_none() {
            check(host, before)?;
        }
        Ok(value)
    })
}
