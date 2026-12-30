use super::*;

extern crate std;
use std::{collections::VecDeque, vec};

#[derive(Debug, Eq, PartialEq)]
enum Event {
    Read(u32, u32),
    Write(u32, u32),
}

struct Registers(VecDeque<Event>);

fn number(value: &str) -> u32 {
    u32::from_str_radix(value, 16).unwrap()
}

impl Registers {
    fn from_transcript(events: &str) -> Self {
        Self(
            events
                .split_whitespace()
                .map(|event| {
                    let mut fields = event.split(':');
                    let operation = fields.next().unwrap();
                    let address = number(fields.next().unwrap());
                    let value = number(fields.next().unwrap());
                    match operation {
                        "r" => Event::Read(address, value),
                        "w" => Event::Write(address, value),
                        _ => panic!("unexpected oracle event {event}"),
                    }
                })
                .collect(),
        )
    }
}

impl RegisterIo for Registers {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let Some(Event::Read(expected, value)) = self.0.pop_front() else {
            panic!("unexpected register read at {offset:x}");
        };
        assert_eq!(expected, offset);
        Ok(value)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        assert_eq!(self.0.pop_front(), Some(Event::Write(offset, value)));
        Ok(())
    }
}

#[test]
#[ignore = "requires the original GV100 DMEM instruction transcript"]
fn compare_original_pmu_dmem_reads() {
    let path = std::env::var_os("NV_RS_PMU_DMEM_ORACLE").unwrap();
    let data = std::fs::read_to_string(path).unwrap();
    let mut cases = 0;
    for row in data.lines() {
        let (input, events) = row.split_once(';').unwrap();
        let mut fields = input.split_whitespace();
        let offset = number(fields.next().unwrap());
        let length = number(fields.next().unwrap()) as usize;
        let status = number(fields.next().unwrap());
        let expected = fields.next().unwrap();
        let mut registers = Registers::from_transcript(events);
        let mut buffer = vec![0x5a; length];
        let result = BootstrapPort(&mut registers).read_dmem(offset, &mut buffer);
        assert_eq!(result.err().map_or(0, |err| err.0), status, "{row}");
        for (index, actual) in buffer.into_iter().enumerate() {
            assert_eq!(
                u32::from(actual),
                number(&expected[index * 2..index * 2 + 2]),
                "{row}"
            );
        }
        assert!(registers.0.is_empty(), "{row}");
        cases += 1;
    }
    assert_eq!(cases, 120);
}

#[test]
#[ignore = "requires the original GV100 DMEM write instruction transcript"]
fn compare_original_pmu_dmem_writes() {
    let path = std::env::var_os("NV_RS_PMU_DMEM_WRITE_ORACLE").unwrap();
    let data = std::fs::read_to_string(path).unwrap();
    let mut cases = 0;
    for row in data.lines() {
        let (input, events) = row.split_once(';').unwrap();
        let mut fields = input.split_whitespace();
        let offset = number(fields.next().unwrap());
        let status = number(fields.next().unwrap());
        let hex = fields.next().unwrap();
        let payload: std::vec::Vec<_> = (0..hex.len())
            .step_by(2)
            .map(|index| number(&hex[index..index + 2]) as u8)
            .collect();
        let mut registers = Registers::from_transcript(events);
        let result = write_dmem(&mut registers, offset, &payload);
        assert_eq!(result.err().map_or(0, |err| err.0), status, "{row}");
        assert!(registers.0.is_empty(), "{row}");
        cases += 1;
    }
    assert_eq!(cases, 120);
}

#[test]
fn command_staging_honors_individual_reservations() {
    use super::super::pmu_command_memory::Allocation;

    let mut memory = CommandMemory::new(0x400, 128).unwrap();
    assert_eq!(memory.allocate(64), Allocation::Allocated { offset: 0x400 });
    assert_eq!(memory.allocate(32), Allocation::Allocated { offset: 0x440 });
    assert!(memory.contains_command(0x400, 64));
    assert!(memory.contains_command(0x440, 32));
    let mut registers = Registers(VecDeque::new());
    for (offset, bytes) in [(0x400, 65), (0x420, 4), (0x441, 1), (0x460, 1), (0x400, 0)] {
        assert_eq!(
            write_command(&mut registers, &memory, offset, &[0; 65][..bytes]),
            Err(INVALID_ARGUMENT)
        );
    }
    memory.release(0x400).unwrap();
    assert_eq!(
        write_command(&mut registers, &memory, 0x400, &[0xaa]),
        Err(INVALID_ARGUMENT)
    );
}

#[test]
fn dmem_ranges_past_64k_are_rejected_without_register_access() {
    let mut registers = Registers(VecDeque::new());
    assert_eq!(
        write_dmem(&mut registers, 0xfffc, &[0; 8]),
        Err(INVALID_ARGUMENT)
    );
    assert_eq!(
        read_dmem(&mut registers, 0xfffc, &mut [0; 8]),
        Err(INVALID_ARGUMENT)
    );
    assert!(registers.0.is_empty());
}
