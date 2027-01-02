use super::*;
extern crate alloc;
use alloc::{vec, vec::Vec};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    Read(u32),
    Write(u32, u32),
}

#[derive(Default)]
struct Mock {
    accesses: Vec<Access>,
    reads: Vec<u32>,
    fail_at: Option<usize>,
}

impl RegisterIo for Mock {
    fn read32(&mut self, at: u32) -> Result<u32, NvStatus> {
        self.accesses.push(Access::Read(at));
        if self.fail_at == Some(self.accesses.len()) {
            return Err(NvStatus(0x77));
        }
        if self.reads.is_empty() {
            Ok(0)
        } else {
            Ok(self.reads.remove(0))
        }
    }
    fn write32(&mut self, at: u32, value: u32) -> Result<(), NvStatus> {
        self.accesses.push(Access::Write(at, value));
        if self.fail_at == Some(self.accesses.len()) {
            Err(NvStatus(0x77))
        } else {
            Ok(())
        }
    }
}

fn port(mode: Mode) -> Port {
    Port { base: 0x1000, mode }
}
fn w(value: u32) -> Access {
    Access::Write(0x11c4, value)
}
fn c(value: u32) -> Access {
    Access::Write(0x11c0, value)
}
fn b() -> Access {
    Access::Read(0x1268)
}
fn status(result: Result<NvStatus, NvStatus>) -> NvStatus {
    result.unwrap()
}

#[test]
fn plain_write_word_three_words_and_tail_exact_accesses() {
    for (offset, input, expected) in [
        (0x20, &[1, 2, 3, 4][..], vec![c(0x0100_0020), w(0x04030201)]),
        (
            0x20,
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12][..],
            vec![c(0x0100_0020), w(0x04030201), w(0x08070605), w(0x0c0b0a09)],
        ),
        (
            0x20,
            &[1, 2, 3, 4, 5][..],
            vec![
                c(0x0100_0020),
                w(0x04030201),
                Access::Read(0x11c4),
                w(0x00000005),
            ],
        ),
    ] {
        let mut io = Mock::default();
        assert_eq!(
            status(write(&mut io, port(Mode::Plain), offset, input)),
            NvStatus::OK
        );
        assert_eq!(io.accesses, expected);
    }
}

#[test]
fn extended_write_boundary_and_protected_word_checks_exact_accesses() {
    let cases = [
        (
            0x00f8,
            &[1, 2, 3, 4][..],
            vec![b(), c(0x0100_00f8), w(0x04030201)],
        ), // below
        (
            0x0100,
            &[1, 2, 3, 4][..],
            vec![b(), c(0x1100_0100), w(0x04030201), Access::Read(0x11c0)],
        ), // at
        (
            0x0104,
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12][..],
            vec![
                b(),
                c(0x1100_0104),
                w(0x04030201),
                Access::Read(0x11c0),
                w(0x08070605),
                Access::Read(0x11c0),
                w(0x0c0b0a09),
                Access::Read(0x11c0),
            ],
        ), // above
        (
            0x0100,
            &[1, 2, 3, 4, 5][..],
            vec![
                b(),
                c(0x1100_0100),
                w(0x04030201),
                Access::Read(0x11c0),
                Access::Read(0x11c4),
                Access::Read(0x11c0),
                w(0x00000005),
                Access::Read(0x11c0),
            ],
        ),
    ];
    for (offset, input, expected) in cases {
        let mut io = Mock {
            reads: vec![0x0000_0001, 0x1122_3344],
            ..Mock::default()
        };
        assert_eq!(
            status(write(&mut io, port(Mode::Extended), offset, input)),
            NvStatus::OK
        );
        assert_eq!(io.accesses, expected);
    }
}

#[test]
fn extended_reads_word_three_words_and_tail_exact_accesses() {
    for (offset, size, expected) in [
        (0x00f8, 4, vec![b(), c(0x0200_00f8), Access::Read(0x11c4)]),
        (
            0x0100,
            12,
            vec![
                b(),
                c(0x1200_0100),
                Access::Read(0x11c4),
                Access::Read(0x11c0),
                Access::Read(0x11c4),
                Access::Read(0x11c0),
                Access::Read(0x11c4),
                Access::Read(0x11c0),
            ],
        ),
        (
            0x0104,
            5,
            vec![
                b(),
                c(0x1200_0104),
                Access::Read(0x11c4),
                Access::Read(0x11c0),
                Access::Read(0x11c4),
                Access::Read(0x11c0),
            ],
        ),
    ] {
        let mut io = Mock {
            reads: vec![1, 2, 3, 4],
            ..Mock::default()
        };
        let mut output = [0u8; 12];
        assert_eq!(
            status(read(
                &mut io,
                port(Mode::Extended),
                offset,
                &mut output[..size]
            )),
            NvStatus::OK
        );
        assert_eq!(io.accesses, expected);
    }
}

#[test]
fn plain_reads_word_three_words_and_tail_exact_accesses() {
    for (size, expected) in [
        (4, vec![c(0x0200_0020), Access::Read(0x11c4)]),
        (
            12,
            vec![
                c(0x0200_0020),
                Access::Read(0x11c4),
                Access::Read(0x11c4),
                Access::Read(0x11c4),
            ],
        ),
        (
            5,
            vec![c(0x0200_0020), Access::Read(0x11c4), Access::Read(0x11c4)],
        ),
    ] {
        let mut io = Mock {
            reads: vec![0x04030201, 0x08070605, 0x0c0b0a09],
            ..Mock::default()
        };
        let mut output = [0u8; 12];
        assert_eq!(
            status(read(&mut io, port(Mode::Plain), 0x20, &mut output[..size])),
            NvStatus::OK
        );
        assert_eq!(io.accesses, expected);
    }
}

#[test]
fn invalid_ranges_do_not_write_and_access_failures_stop_immediately() {
    for (offset, size, expected_status, expected) in [
        (0x00fc, 8, ARGUMENT, vec![b()]),   // crosses boundary
        (0xffff_fffc, 8, ARGUMENT, vec![]), // overflow
        (3, 4, ARGUMENT, vec![]),           // unaligned
        (0x20, 0, ARGUMENT, vec![]),        // empty
    ] {
        let mut io = Mock {
            reads: vec![1],
            ..Mock::default()
        };
        let input = [0u8; 8];
        assert_eq!(
            status(write(&mut io, port(Mode::Extended), offset, &input[..size])),
            expected_status
        );
        assert_eq!(io.accesses, expected);
    }
    // Boundary read, control write, data operation, and protected check.
    for failed in 1..=4 {
        let mut io = Mock {
            reads: vec![1, 0],
            fail_at: Some(failed),
            ..Mock::default()
        };
        let result = write(&mut io, port(Mode::Extended), 0x100, &[1, 2, 3, 4]);
        assert_eq!(result, Err(NvStatus(0x77)));
        assert_eq!(io.accesses.len(), failed);
    }
}

#[test]
fn every_plain_and_extended_read_write_register_failure_is_returned_at_once() {
    for (mode, is_read, count) in [
        (Mode::Plain, false, 2),
        (Mode::Extended, false, 4),
        (Mode::Plain, true, 2),
        (Mode::Extended, true, 4),
    ] {
        for failed in 1..=count {
            let mut io = Mock {
                reads: vec![1, 0, 0],
                fail_at: Some(failed),
                ..Mock::default()
            };
            let mut output = [0u8; 4];
            let result = if is_read {
                read(
                    &mut io,
                    port(mode),
                    if mode == Mode::Extended { 0x100 } else { 0x20 },
                    &mut output,
                )
            } else {
                write(
                    &mut io,
                    port(mode),
                    if mode == Mode::Extended { 0x100 } else { 0x20 },
                    &[0; 4],
                )
            };
            assert_eq!(
                result,
                Err(NvStatus(0x77)),
                "{mode:?}, read={is_read}, access={failed}"
            );
            assert_eq!(
                io.accesses.len(),
                failed,
                "{mode:?}, read={is_read}, access={failed}"
            );
        }
    }
}

#[test]
fn protected_error_stops_at_first_middle_or_last_word() {
    for (failed_word, words) in [(1, 3), (2, 3), (3, 3)] {
        let mut reads = vec![1];
        for index in 0..words {
            reads.push(if index + 1 == failed_word {
                0x2000_0000
            } else {
                0
            });
        }
        let mut io = Mock {
            reads,
            ..Mock::default()
        };
        assert_eq!(
            status(write(&mut io, port(Mode::Extended), 0x100, &[0; 12])),
            PORT_ERROR
        );
        assert_eq!(io.accesses.len(), 2 + failed_word * 2);
    }
}

#[test]
fn extended_boundary_and_control_fail_closed_on_pri_fault_and_bus_loss() {
    for bad in [u32::MAX, 0xbad0_0000, 0xbadf_5040] {
        // 1. Boundary read (0x268) returning a PRI fault or bus loss must fail with
        // outer Err(INVALID_STATE) before writing CONTROL or touching DATA.
        let mut io = Mock {
            reads: vec![bad],
            ..Mock::default()
        };
        assert_eq!(
            write(&mut io, port(Mode::Extended), 0x100, &[1, 2, 3, 4]),
            Err(crate::rmapi::status::INVALID_STATE)
        );
        assert_eq!(io.accesses, vec![b()]);

        let mut io = Mock {
            reads: vec![bad],
            ..Mock::default()
        };
        let mut out = [0u8; 4];
        assert_eq!(
            read(&mut io, port(Mode::Extended), 0x100, &mut out),
            Err(crate::rmapi::status::INVALID_STATE)
        );
        assert_eq!(io.accesses, vec![b()]);

        // 2. Protected CONTROL (0x1c0) read returning a PRI fault or bus loss must fail
        // with outer Err(INVALID_STATE), not inner Ok(PORT_ERROR).
        let mut io = Mock {
            reads: vec![1, bad],
            ..Mock::default()
        };
        assert_eq!(
            write(&mut io, port(Mode::Extended), 0x100, &[1, 2, 3, 4]),
            Err(crate::rmapi::status::INVALID_STATE)
        );
        assert_eq!(
            io.accesses,
            vec![b(), c(0x1100_0100), w(0x0403_0201), Access::Read(0x11c0)]
        );

        let mut io = Mock {
            reads: vec![1, 0x1234_5678, bad],
            ..Mock::default()
        };
        assert_eq!(
            read(&mut io, port(Mode::Extended), 0x100, &mut out),
            Err(crate::rmapi::status::INVALID_STATE)
        );
        assert_eq!(
            io.accesses,
            vec![
                b(),
                c(0x1200_0100),
                Access::Read(0x11c4),
                Access::Read(0x11c0)
            ]
        );

        // 3. DATA (0x1c4) words matching 0xffff_ffff / 0xbad0_0000 / 0xbadf_5040 are valid
        // DMEM payload and must be read and tail-preserved without error.
        let mut io = Mock {
            reads: vec![1, bad, 0],
            ..Mock::default()
        };
        let mut out = [0u8; 4];
        assert_eq!(
            read(&mut io, port(Mode::Extended), 0x100, &mut out),
            Ok(NvStatus::OK)
        );
        assert_eq!(out, bad.to_le_bytes());

        let mut io = Mock {
            reads: vec![1, bad, 0, 0],
            ..Mock::default()
        };
        assert_eq!(
            write(&mut io, port(Mode::Extended), 0x100, &[0xaa]),
            Ok(NvStatus::OK)
        );
        let expected_word = (bad & 0xffff_ff00) | 0xaa;
        assert_eq!(
            io.accesses,
            vec![
                b(),
                c(0x1100_0100),
                Access::Read(0x11c4),
                Access::Read(0x11c0),
                w(expected_word),
                Access::Read(0x11c0),
            ]
        );
    }
}
