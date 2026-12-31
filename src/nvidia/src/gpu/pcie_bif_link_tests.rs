//! Compares the Pascal link change with the executed original (`tools/generate_pascal_link_oracle.py`).
extern crate std;
use super::*;
use std::vec::Vec;

const VECTORS: &str = include_str!("pcie_bif_link_vectors.txt");

/// The link model of the generator.
struct Link {
    status: u32,
    config: u32,
    hold: u32,
    power: u32,
    cap: u32,
    succeeds_at: u32,
    lost: u32,
    busy: u32,
    attempts: u32,
    writes: Vec<u32>,
}

impl RegisterIo for Link {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        Ok(match offset {
            NV_XVE_LINK_CONTROL_STATUS => self.status,
            NV_XP_DL_MGR_0 => self.hold,
            NV_XVE_PRIV_XV_0 => self.power,
            NV_XP_PL_LINK_CONFIG_0 => {
                self.busy = self.busy.saturating_sub(1);
                if self.busy == 0 && self.config & 0x1f != 0 {
                    self.config &= !0x1f;
                    self.attempts += 1;
                    if self.attempts >= self.succeeds_at {
                        let speed = (3 - (self.config >> 18 & 3)).min(self.cap);
                        self.status = self.status & !0xf_0000 | speed << 16;
                    }
                }
                self.config
            }
            _ => panic!("read of {offset:#x}"),
        })
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        match offset {
            NV_XP_DL_MGR_0 => self.hold = value,
            NV_XVE_PRIV_XV_0 => self.power = value,
            NV_XP_PL_LINK_CONFIG_0 => {
                self.writes.push(value);
                if self.lost > 0 {
                    self.lost -= 1;
                    return Ok(());
                }
                self.config = value;
                self.busy = if value & 0x1f != 0 { 2 } else { 0 };
            }
            _ => panic!("write to {offset:#x}"),
        }
        Ok(())
    }
}

#[test]
fn the_link_change_writes_what_the_original_writes_on_each_pascal() {
    let mut changes = [0; 2];
    for line in VECTORS.lines().filter(|line| !line.starts_with('#')) {
        let (case, result) = line.split_once(" = ").expect("case = result");
        let case: Vec<_> = case.split(' ').collect();
        let (numbers, registers) = case.split_at(6);
        let numbers = numbers.iter().map(|text| text.parse::<u32>().unwrap());
        let [lanes, before, target, cap, succeeds_at, lost] =
            numbers.collect::<Vec<_>>().try_into().unwrap();
        let hex = |text: &str| u32::from_str_radix(text, 16).unwrap();
        let [config, hold, power] = [0, 1, 2].map(|at| hex(registers[at]));
        let mut link = Link {
            status: 0x1000_0000 | lanes << 20 | before << 16,
            config,
            hold,
            power,
            cap,
            succeeds_at,
            lost,
            busy: 0,
            attempts: 0,
            writes: Vec::new(),
        };
        let speed = |raw| PcieSpeed::from_u32(raw).unwrap();
        let mut bridge = UpstreamTlsState {
            prev_tls: None,
            port: None,
        };
        let changed = trigger_pascal_xp_link_change(
            &mut link,
            speed(before),
            speed(target),
            &mut bridge,
            &mut |_| panic!("the bridge has no target to restore"),
            None,
            None,
            false,
            &mut |_| {},
        );
        let result: Vec<_> = result.split(' ').collect();
        let mut expected: Vec<_> = result[2].split(',').map(hex).collect();
        if result[0] == "0" {
            changes[0] += 1;
            assert_eq!(changed.ok(), Some((speed(before), speed(target))), "{line}");
        } else {
            // The last write of the original keeps the speed that the link has. This driver goes back
            // to the speed and width from before, so only the attempts are the same.
            changes[1] += 1;
            let status = changed.err().map(|failed| failed.error.status);
            assert_eq!(status, Some(NvStatus(hex(result[0]))), "{line}");
            expected.pop();
            assert_eq!(expected.len(), 12, "{line}");
            assert!(link.writes.len() >= 12, "{line}");
            link.writes.truncate(12);
        }
        assert_eq!(link.writes, expected, "{line}");
        assert_eq!((link.hold, link.power), (hold, power), "{line}");
    }
    assert_eq!(changes, [62, 2]);
}
