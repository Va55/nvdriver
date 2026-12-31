extern crate alloc;
use super::*;
use alloc::{vec, vec::Vec};

#[derive(Default)]
struct Recorder {
    writes: Vec<(u32, u32)>,
    fail_at: Option<usize>,
}

impl RegisterIo for Recorder {
    fn read32(&mut self, _: u32) -> Result<u32, NvStatus> {
        Ok(0)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.writes.push((offset, value));
        if self.fail_at == Some(self.writes.len()) {
            Err(NvStatus(0x77))
        } else {
            Ok(())
        }
    }
}

#[test]
fn stock_loader_writes_control_tags_and_65_words_in_order() {
    let source: Vec<u8> = (0..65u32).flat_map(u32::to_le_bytes).collect();
    let transfer = Transfer {
        destination: 0x340,
        bytes: source.len() as u32,
        secure: 1,
        tag: 0x1200,
        port: 0,
    };
    let mut io = Recorder::default();
    assert_eq!(load(&mut io, &source, transfer, 65), Ok(68));
    let mut expected = vec![(0x180, 0x1100_0340), (0x188, 0x12)];
    for word in 0..64u32 {
        expected.push((0x184, word));
    }
    expected.push((0x188, 0x13));
    expected.push((0x184, 64));
    assert_eq!(io.writes, expected);
}

#[test]
fn failed_control_tag_and_data_writes_stop_at_the_same_access() {
    let transfer = Transfer {
        destination: 0,
        bytes: 4,
        secure: 0,
        tag: 0,
        port: 0,
    };
    for (failed, expected) in [
        (1, vec![(0x180, 0x0100_0000)]),
        (2, vec![(0x180, 0x0100_0000), (0x188, 0)]),
        (
            3,
            vec![(0x180, 0x0100_0000), (0x188, 0), (0x184, 0x0403_0201)],
        ),
    ] {
        let mut io = Recorder {
            fail_at: Some(failed),
            ..Recorder::default()
        };
        let result = load(&mut io, &[1, 2, 3, 4], transfer, 1);
        assert_eq!(
            result,
            Err(Error::Transport {
                status: NvStatus(0x77),
                writes_completed: (failed - 1) as u32,
            })
        );
        assert_eq!(io.writes, expected);
    }
}

#[test]
fn blocks_are_padded_and_an_empty_image_only_sets_the_port() {
    let mut io = Recorder::default();
    load_blocks(&mut io, &[1, 2, 3, 4, 5], 0x200, true, 7).unwrap();
    let mut expected = vec![
        (0x180, 0x1100_0200),
        (0x188, 7),
        (0x184, 0x0403_0201),
        (0x184, 5),
    ];
    expected.resize(2 + 64, (0x184, 0));
    assert_eq!(io.writes, expected);

    let mut io = Recorder::default();
    load_blocks(&mut io, &[], 0, false, 0).unwrap();
    assert_eq!(io.writes, [(0x180, 0x0100_0000)]);
}
