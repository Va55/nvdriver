//! GV100 OBJMC StateLoad: class body _nv043630rm, selected HAL _nv043573rm.
//! It enables the engines in PMC and then resets MC engine 2 through
//! _nv043634rm, whose GV100 translation _nv043619rm maps engine 2 to PMC
//! enable bit 30 and whose reset leaf _nv041568rm rewrites that bit.
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

pub const PMC_ENABLE: u32 = 0x200;
/// PMC enable bit selected for MC engine 2 by _nv043619rm.
pub const ENGINE_2_ENABLE: u32 = 0x4000_0000;
const SETTLE_US: u32 = 2;
const GM107_CE0_ENABLE: u32 = 1 << 6;
const GM107_CE2_ENABLE: u32 = 1 << 21;
const PMC_ACCESS_FAILED: NvStatus = NvStatus(0xffff);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inputs {
    /// Byte 190a of the GPU+1f70 object; `None` when that object is absent.
    pub gpu_1f70_190a: Option<bool>,
    pub gpu_52fc: bool,
    pub gpu_6d29: bool,
}

pub trait Io: RegisterIo {
    /// os_delay_us.
    fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus>;
}

/// Returns the executed original status, which is always success on this
/// path. A register or delay provider failure is the outer error.
pub fn load<I: Io>(io: &mut I, inputs: Inputs) -> Result<NvStatus, NvStatus> {
    let keep_engine_2 = inputs.gpu_1f70_190a == Some(false);
    let enable = io.read32(PMC_ENABLE)?;
    let value = if inputs.gpu_52fc && inputs.gpu_6d29 {
        enable & 1 | 0xffef_fffe
    } else {
        enable | 0xffff_fffe
    };
    io.write32(PMC_ENABLE, value)?;
    io.delay_us(SETTLE_US)?;
    let enable = io.read32(PMC_ENABLE)?;
    let value = if keep_engine_2 {
        enable | ENGINE_2_ENABLE
    } else {
        enable & !ENGINE_2_ENABLE
    };
    io.write32(PMC_ENABLE, value)?;
    io.delay_us(SETTLE_US)?;
    Ok(NvStatus::OK)
}

/// Release both GTX 750 Ti copy engines in the observed GM107 bring-up order.
///
/// If CE0 latches and CE2 fails, bring-up stops with CE0 enabled. A retry reads
/// PMC_ENABLE again and enables only the copy engines whose bits are clear.
pub fn enable_gm107_copy_engines(io: &mut impl Io) -> Result<(), NvStatus> {
    for mask in [GM107_CE0_ENABLE, GM107_CE2_ENABLE] {
        let enabled = read_pmc_enable(io)?;
        if enabled & mask != 0 {
            continue;
        }
        io.write32(PMC_ENABLE, enabled | mask)?;
        let readback = io.read32(PMC_ENABLE)?;
        io.delay_us(SETTLE_US)?;
        if super::bar0_poll::is_pri_fault_word(readback) || readback & mask == 0 {
            return Err(PMC_ACCESS_FAILED);
        }
    }
    Ok(())
}

fn read_pmc_enable(io: &mut impl Io) -> Result<u32, NvStatus> {
    let value = io.read32(PMC_ENABLE)?;
    if !super::bar0_poll::is_pri_fault_word(value) {
        Ok(value)
    } else {
        Err(PMC_ACCESS_FAILED)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::{format, string::String, vec::Vec};

    struct Model {
        reads: Vec<u32>,
        trace: Vec<String>,
        fail_delay: bool,
    }
    impl RegisterIo for Model {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            let value = self.reads.remove(0);
            self.trace.push(format!("r:{offset:x}:{value:x}"));
            Ok(value)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.trace.push(format!("w:{offset:x}:{value:x}"));
            Ok(())
        }
    }
    impl Io for Model {
        fn delay_us(&mut self, microseconds: u32) -> Result<(), NvStatus> {
            if self.fail_delay {
                return Err(NvStatus::NOT_SUPPORTED);
            }
            self.trace.push(format!("t:{microseconds:x}"));
            Ok(())
        }
    }

    #[test]
    fn gm107_copy_engine_enable_order_and_idempotency() {
        let mut model = Model {
            reads: std::vec![0xf011_312c, 0xf011_316c, 0xf011_316c, 0xf031_316c],
            trace: Vec::new(),
            fail_delay: false,
        };
        assert_eq!(enable_gm107_copy_engines(&mut model), Ok(()));
        assert_eq!(
            model.trace,
            [
                "r:200:f011312c",
                "w:200:f011316c",
                "r:200:f011316c",
                "t:2",
                "r:200:f011316c",
                "w:200:f031316c",
                "r:200:f031316c",
                "t:2",
            ]
        );

        model.trace.clear();
        model.reads = std::vec![0xf031_316c, 0xf031_316c];
        assert_eq!(enable_gm107_copy_engines(&mut model), Ok(()));
        assert_eq!(model.trace, ["r:200:f031316c", "r:200:f031316c"]);
    }

    #[test]
    fn gm107_copy_engine_enable_stops_when_ce0_does_not_latch() {
        let mut model = Model {
            reads: std::vec![0xf011_312c, 0xf011_312c],
            trace: Vec::new(),
            fail_delay: false,
        };
        assert_eq!(
            enable_gm107_copy_engines(&mut model),
            Err(PMC_ACCESS_FAILED)
        );
        assert_eq!(
            model.trace,
            ["r:200:f011312c", "w:200:f011316c", "r:200:f011312c", "t:2"]
        );
    }

    #[test]
    fn gm107_copy_engine_enable_resumes_after_ce2_does_not_latch() {
        let mut model = Model {
            reads: std::vec![0xf011_312c, 0xf011_316c, 0xf011_316c, 0xf011_316c],
            trace: Vec::new(),
            fail_delay: false,
        };
        assert_eq!(
            enable_gm107_copy_engines(&mut model),
            Err(PMC_ACCESS_FAILED)
        );
        assert_eq!(
            model.trace,
            [
                "r:200:f011312c",
                "w:200:f011316c",
                "r:200:f011316c",
                "t:2",
                "r:200:f011316c",
                "w:200:f031316c",
                "r:200:f011316c",
                "t:2",
            ]
        );

        model.trace.clear();
        model.reads = std::vec![0xf011_316c, 0xf011_316c, 0xf031_316c];
        assert_eq!(enable_gm107_copy_engines(&mut model), Ok(()));
        assert_eq!(
            model.trace,
            [
                "r:200:f011316c",
                "r:200:f011316c",
                "w:200:f031316c",
                "r:200:f031316c",
                "t:2",
            ]
        );
    }

    #[test]
    fn observed_idle_value_enables_engines_and_clears_engine_2() {
        // 0x42001120 is the PMC enable word of an idle physical V100.
        let mut model = Model {
            reads: std::vec![0x4200_1120, 0x5fec_dff1],
            trace: Vec::new(),
            fail_delay: false,
        };
        let inputs = Inputs {
            gpu_1f70_190a: None,
            gpu_52fc: false,
            gpu_6d29: false,
        };
        assert_eq!(load(&mut model, inputs), Ok(NvStatus::OK));
        assert_eq!(
            model.trace,
            [
                "r:200:42001120",
                "w:200:fffffffe",
                "t:2",
                "r:200:5fecdff1",
                "w:200:1fecdff1",
                "t:2"
            ]
        );
    }

    #[test]
    fn unavailable_delay_stops_before_the_engine_reset() {
        let mut model = Model {
            reads: std::vec![0, 0],
            trace: Vec::new(),
            fail_delay: true,
        };
        let inputs = Inputs {
            gpu_1f70_190a: Some(false),
            gpu_52fc: true,
            gpu_6d29: true,
        };
        assert_eq!(load(&mut model, inputs), Err(NvStatus::NOT_SUPPORTED));
        assert_eq!(model.trace, ["r:200:0", "w:200:ffeffffe"]);
    }

    #[test]
    #[ignore = "requires the hash-pinned original MC load oracle"]
    fn compare_original_mc_load() {
        let path = std::env::var_os("NV_RS_MC_LOAD_ORACLE").expect("generate the oracle first");
        let fixture = std::fs::read_to_string(path).unwrap();
        let mut count = 0;
        for line in fixture.lines() {
            let (inputs, rest) = line.split_once(';').unwrap();
            let (status, expected) = rest.split_once(';').unwrap();
            let words: Vec<u32> = inputs
                .split_whitespace()
                .map(|word| u32::from_str_radix(word, 16).unwrap())
                .collect();
            let [child, byte_190a, gpu_52fc, gpu_6d29, first, second] = words.as_slice() else {
                panic!("malformed MC load oracle");
            };
            let mut model = Model {
                reads: std::vec![*first, *second],
                trace: Vec::new(),
                fail_delay: false,
            };
            let outcome = load(
                &mut model,
                Inputs {
                    gpu_1f70_190a: (*child != 0).then_some(*byte_190a != 0),
                    gpu_52fc: *gpu_52fc != 0,
                    gpu_6d29: *gpu_6d29 != 0,
                },
            )
            .unwrap();
            assert_eq!(
                outcome.0,
                u32::from_str_radix(status, 16).unwrap(),
                "{line}"
            );
            assert_eq!(model.trace.join(" "), expected, "{line}");
            count += 1;
        }
        assert_eq!(count, 160);
    }
}
