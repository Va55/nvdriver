//! Start of a Falcon CPU, for every engine that stock starts with `_nv028764rm`.
use super::{bar0_poll::read32_checked, registers::RegisterIo};
use nv_rs_abi::NvStatus;

const CPUCTL: u32 = 0x100;
const CPUCTL_ALIAS: u32 = 0x130;
const STARTCPU: u32 = 1 << 1;
const ALIAS_EN: u32 = 1 << 6;

/// `_nv028764rm`, `kflcnStartCpu_TU102`: a secure image can close CPUCTL to the driver. The alias
/// register then takes the start. Fails closed with `INVALID_STATE` on PRI-fault or bus-loss reads.
pub fn start(io: &mut impl RegisterIo, base: u32) -> Result<(), NvStatus> {
    let alias = read32_checked(io, base.wrapping_add(CPUCTL))? & ALIAS_EN != 0;
    let register = if alias { CPUCTL_ALIAS } else { CPUCTL };
    io.write32(base.wrapping_add(register), STARTCPU)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::{vec, vec::Vec};

    struct Falcon {
        cpuctl: Result<u32, NvStatus>,
        write: Result<(), NvStatus>,
        writes: Vec<(u32, u32)>,
    }

    impl RegisterIo for Falcon {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            assert_eq!((offset, self.writes.len()), (0x84_0100, 0));
            self.cpuctl
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes.push((offset, value));
            self.write
        }
    }

    #[test]
    fn start_goes_to_the_register_that_is_open() {
        let lost = NvStatus(0xf);
        for (cpuctl, write, expected) in [
            (Ok(0x10), Ok(()), vec![(0x84_0100, 2)]),
            (Ok(0x50), Ok(()), vec![(0x84_0130, 2)]),
            (Ok(0x10), Err(lost), vec![(0x84_0100, 2)]),
            (Err(lost), Ok(()), vec![]),
        ] {
            let mut io = Falcon {
                cpuctl,
                write,
                writes: vec![],
            };
            assert_eq!(start(&mut io, 0x84_0000), cpuctl.and(write));
            assert_eq!(io.writes, expected);
        }
    }

    #[test]
    fn start_fails_closed_on_pri_fault_and_bus_loss() {
        for bad in [0xbadf_5040, 0xbad0_0040, u32::MAX] {
            let mut io = Falcon {
                cpuctl: Ok(bad),
                write: Ok(()),
                writes: vec![],
            };
            assert_eq!(
                start(&mut io, 0x84_0000),
                Err(crate::rmapi::status::INVALID_STATE)
            );
            assert!(io.writes.is_empty());
        }
    }
}
