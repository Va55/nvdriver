extern crate std;
use super::*;
use std::{collections::BTreeMap, fs, vec::Vec};

struct Bus {
    registers: BTreeMap<u32, u32>,
    events: Vec<(u32, u32)>,
    fail: Option<usize>,
}
impl RegisterIo for Bus {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let value = *self.registers.get(&offset).unwrap_or(&0);
        self.events.push((offset, value));
        if self.fail == Some(self.events.len()) {
            return Err(NvStatus(0x40));
        }
        Ok(value)
    }
    fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
        panic!("discovery wrote a register")
    }
}
fn bus(bit: u32, runlist: u32, with_gr: bool) -> Bus {
    let mut registers = BTreeMap::from([(0x2004, 0x10001), (0x2390, 1 << runlist)]);
    let sec2 = [
        0x80000005 | (5 << 3),
        0x80000003 | (13 << 2),
        0x3e | (bit << 9) | (11 << 15) | (runlist << 21) | (2 << 26),
    ];
    let mut words = Vec::new();
    if with_gr {
        words.extend([
            0x80000005 | (1 << 3),
            0x80000003,
            0x3e | (12 << 9) | (runlist << 21),
        ]);
    }
    words.extend(sec2);
    for (index, value) in words.into_iter().enumerate() {
        registers.insert(0x22700 + index as u32 * 4, value);
    }
    Bus {
        registers,
        events: Vec::new(),
        fail: None,
    }
}

#[test]
#[ignore = "run tools/gp106/check.sh inputs"]
fn original_gp106_ptop_and_mc_mask_projection() {
    let mut index = 0;
    for bit in [0, 14, 22, 31] {
        for runlist in [0, 3, 7] {
            for gr in [false, true] {
                let mut io = bus(bit, runlist, gr);
                assert_eq!(
                    read(&mut io).unwrap(),
                    Sec2 {
                        enable_mask: 1 << bit,
                        mc_engine: 0x2f,
                        runlist: runlist as u8,
                        reset_bit: bit as u8,
                        interrupt_bit: 11,
                        fifo_tag: 2
                    }
                );
                let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(std::format!(
                    "../../target/gp106-sec2-inputs/inputs-{index}.txt"
                ));
                let original: Vec<_> = fs::read_to_string(path)
                    .unwrap()
                    .lines()
                    .map(|line| {
                        let fields: Vec<_> = line.split_whitespace().collect();
                        assert_eq!(fields[0], "r");
                        (
                            u32::from_str_radix(fields[1], 16).unwrap(),
                            u32::from_str_radix(fields[2], 16).unwrap(),
                        )
                    })
                    .collect();
                assert_eq!(io.events, original);
                for fail in 1..=original.len() {
                    let mut io = bus(bit, runlist, gr);
                    io.fail = Some(fail);
                    assert_eq!(read(&mut io), Err(Error::Register(NvStatus(0x40))));
                    assert_eq!(io.events, original[..fail]);
                }
                index += 1;
            }
        }
    }
}

#[test]
fn absent_and_unsupported_input_cannot_publish_an_enable_mask() {
    let mut io = bus(14, 0, false);
    io.registers.insert(0x22704, 0x80000003);
    assert_eq!(read(&mut io), Err(Error::Absent));
    let mut io = bus(14, 0, false);
    io.registers.insert(0x2390, 0);
    assert_eq!(read(&mut io), Err(Error::Format));
    let mut io = bus(14, 0, false);
    io.registers.insert(0x22708, 0x80001c3e);
    assert_eq!(read(&mut io), Err(Error::Format));
    let mut io = bus(14, 0, false);
    io.registers.insert(0x2004, 17);
    assert_eq!(read(&mut io), Err(Error::Pbdma));
    assert_eq!(io.events.len(), 1);
}

#[test]
fn pri_fault_and_bus_loss_fail_closed_with_register_error() {
    for bad in [0xbadf_5040, 0xbad0_0005, u32::MAX] {
        // Initial PBDMA count read.
        let mut io = bus(14, 0, false);
        io.registers.insert(0x2004, bad);
        assert_eq!(read(&mut io), Err(Error::Register(NvStatus(0x40))));
        assert_eq!(io.events.len(), 1);

        // Runlist mask read.
        let mut io = bus(14, 0, false);
        io.registers.insert(0x2390, bad);
        assert_eq!(read(&mut io), Err(Error::Register(NvStatus(0x40))));
        assert_eq!(io.events.len(), 2);

        // PTOP entry read.
        let mut io = bus(14, 0, false);
        io.registers.insert(0x22700, bad);
        assert_eq!(read(&mut io), Err(Error::Register(NvStatus(0x40))));
        assert_eq!(io.events.len(), 3);
    }

    // Final PBDMA count read (use a dedicated override so the first read stays valid).
    struct FinalFault {
        inner: Bus,
        seen_2004: usize,
        bad: u32,
    }
    impl RegisterIo for FinalFault {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            if offset == 0x2004 {
                self.seen_2004 += 1;
                if self.seen_2004 == 2 {
                    self.inner.events.push((offset, self.bad));
                    return Ok(self.bad);
                }
            }
            self.inner.read32(offset)
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.inner.write32(offset, value)
        }
    }
    for bad in [0xbadf_5040, 0xbad0_0001, u32::MAX] {
        let mut io = FinalFault {
            inner: bus(14, 0, false),
            seen_2004: 0,
            bad,
        };
        assert_eq!(read(&mut io), Err(Error::Register(NvStatus(0x40))));
        assert_eq!(io.seen_2004, 2);
        assert_eq!(io.inner.events.len(), 67);
    }
}
