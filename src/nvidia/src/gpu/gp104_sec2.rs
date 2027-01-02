// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! GP104 SEC2 EMEM command/message queue transport for signed FECS/GPCCS bootstrap.
//! Stock `580.178.04` `nv-kernel.o_binary` offsets: `_nv055749rm`/`_nv055594rm`
//! (`0x87a00`/`0x87a04`/`0x87a30`/`0x87a34`), `_nv055648rm` (`0x87ac0`/`0x87ac4`), `_nv055741rm` (`0x100_0000`).

use super::{gp106_sec2_boot, gr_golden::is_pri_error, registers::RegisterIo};
use crate::le;
use nv_rs_abi::NvStatus;

const EMEM_BASE: u32 = 0x100_0000;
const EMEM_END: u32 = 0x101_0000;
pub const SEC2_BASE: u32 = gp106_sec2_boot::BASE;
const CMD_HEAD: u32 = SEC2_BASE + 0xa00;
const CMD_TAIL: u32 = SEC2_BASE + 0xa04;
const MSG_HEAD: u32 = SEC2_BASE + 0xa30;
const MSG_TAIL: u32 = SEC2_BASE + 0xa34;
const EMEM_CTRL: u32 = SEC2_BASE + 0xac0;
const EMEM_DATA: u32 = SEC2_BASE + 0xac4;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum GraphicsFalcon {
    Fecs = 2,
    Gpccs = 3,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootstrapReplyError {
    UnexpectedReply,
    Firmware(u32),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Io(NvStatus),
    Malformed,
    Timeout,
    Rejected(BootstrapReplyError),
}
impl From<NvStatus> for Error {
    fn from(s: NvStatus) -> Self {
        Self::Io(s)
    }
}
/// Build an `RM_SEC2_UNIT_ACR` `BOOTSTRAP_FALCON` command (16 bytes).
pub fn bootstrap_command(falcon: GraphicsFalcon, seq: u8) -> [u8; 16] {
    let mut cmd = [8, 16, 3, seq, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    le::idx::put_u32(&mut cmd, 12, falcon as u32);
    cmd
}
/// Validate a 16-byte `RM_SEC2_UNIT_ACR` bootstrap reply for `falcon` and `seq`.
pub fn check_bootstrap_reply(
    r: &[u8],
    f: GraphicsFalcon,
    s: u8,
) -> Result<(), BootstrapReplyError> {
    let bad = r.len() != 16 || r[0] != 8 || r[1] != 16 || r[3] != s || r[4] != 0;
    if bad || le::idx::u32(r, 12) != f as u32 {
        return Err(BootstrapReplyError::UnexpectedReply);
    }
    match le::idx::u32(r, 8) {
        0 => Ok(()),
        status => Err(BootstrapReplyError::Firmware(status)),
    }
}
#[derive(Clone, Copy)]
struct Ring(u32, u32);
impl Ring {
    fn from_desc(entry: &[u8]) -> Result<Self, Error> {
        let (start, size) = (le::idx::u32(entry, 0), u32::from(le::idx::u16(entry, 4)));
        let end = start.checked_add(size).ok_or(Error::Malformed)?;
        if entry[6] != 0
            || start < EMEM_BASE
            || end > EMEM_END
            || size < 36
            || (start | size) & 3 != 0
        {
            return Err(Error::Malformed);
        }
        Ok(Self(start, end))
    }
    fn contains(self, pos: u32) -> bool {
        pos >= self.0 && pos < self.1 && pos & 3 == 0
    }
}
struct Bus<'a, R, W> {
    io: &'a mut R,
    polls: usize,
    wait: W,
}
impl<R: RegisterIo, W: FnMut()> Bus<'_, R, W> {
    fn read_emem(&mut self, addr: u32, buf: &mut [u8]) -> Result<(), Error> {
        self.io.write32(EMEM_CTRL, (1 << 25) | (addr - EMEM_BASE))?;
        for w in buf.as_chunks_mut::<4>().0 {
            le::idx::put_u32(w, 0, self.io.read32(EMEM_DATA)?);
        }
        Ok(())
    }
    fn write_emem(&mut self, addr: u32, buf: &[u8]) -> Result<(), Error> {
        self.io.write32(EMEM_CTRL, (1 << 24) | (addr - EMEM_BASE))?;
        for w in buf.as_chunks::<4>().0 {
            self.io.write32(EMEM_DATA, le::idx::u32(w, 0))?;
        }
        Ok(())
    }
    fn cursors(&mut self, head_reg: u32, tail_reg: u32, ring: Ring) -> Result<(u32, u32), Error> {
        let (h, t) = (self.io.read32(head_reg)?, self.io.read32(tail_reg)?);
        if !ring.contains(h) || !ring.contains(t) {
            return Err(Error::Malformed);
        }
        Ok((h, t))
    }

    fn init_queues(&mut self) -> Result<(Ring, Ring), Error> {
        for _ in 0..self.polls {
            let (h, t) = (self.io.read32(MSG_HEAD)?, self.io.read32(MSG_TAIL)?);
            if is_pri_error(h) || is_pri_error(t) {
                return Err(Error::Malformed);
            }
            if h == t {
                (self.wait)();
                continue;
            }
            if t < EMEM_BASE || t & 3 != 0 || t.checked_add(32) != Some(h) || h > EMEM_END {
                return Err(Error::Malformed);
            }
            let mut init = [0u8; 32];
            self.read_emem(t, &mut init)?;
            if init[0] != 1 || init[1] != 32 || init[4] != 0 || init[5] != 2 {
                return Err(Error::Malformed);
            }
            let a = Ring::from_desc(&init[8..16])?;
            let b = Ring::from_desc(&init[16..24])?;
            let (cmd, msg) = match (init[15], init[23]) {
                (0, 1) => (a, b),
                (1, 0) => (b, a),
                _ => return Err(Error::Malformed),
            };
            if (cmd.0 < msg.1 && msg.0 < cmd.1) || !msg.contains(t) || !msg.contains(h) {
                return Err(Error::Malformed);
            }
            self.io.write32(MSG_TAIL, h)?;
            return Ok((cmd, msg));
        }
        Err(Error::Timeout)
    }
    fn send(&mut self, ring: Ring, cmd: &[u8; 16]) -> Result<(), Error> {
        for _ in 0..self.polls {
            let (h, t) = self.cursors(CMD_HEAD, CMD_TAIL, ring)?;
            let addr = if (h < t && t - h > 16) || (h >= t && ring.1 - h >= 20) {
                h
            } else if h >= t && t - ring.0 > 16 {
                self.write_emem(h, &[0, 4, 0, 0])?;
                ring.0
            } else {
                (self.wait)();
                continue;
            };
            self.write_emem(addr, cmd)?;
            self.io.write32(CMD_HEAD, addr + 16)?;
            return Ok(());
        }
        Err(Error::Timeout)
    }
    fn recv(&mut self, ring: Ring, falcon: GraphicsFalcon, seq: u8) -> Result<(), Error> {
        for _ in 0..self.polls {
            let (h, t) = self.cursors(MSG_HEAD, MSG_TAIL, ring)?;
            let pos = if h < t { ring.0 } else { t };
            if h == pos {
                (self.wait)();
                continue;
            }
            if h - pos < 16 {
                return Err(Error::Malformed);
            }
            let mut reply = [0u8; 16];
            self.read_emem(pos, &mut reply)?;
            check_bootstrap_reply(&reply, falcon, seq).map_err(Error::Rejected)?;
            self.io.write32(MSG_TAIL, pos + 16)?;
            return Ok(());
        }
        Err(Error::Timeout)
    }
}

/// Requires exclusive access to SEC2 after ACR has installed the GP104 WPR.
/// After an error the caller must stop SEC2 before using the queues again.
pub fn bootstrap_graphics(
    io: &mut impl RegisterIo,
    polls: usize,
    wait: impl FnMut(),
) -> Result<(), Error> {
    let mut bus = Bus { io, polls, wait };
    let (cmd, msg) = bus.init_queues()?;
    for (seq, f) in [(0, GraphicsFalcon::Fecs), (1, GraphicsFalcon::Gpccs)] {
        bus.send(cmd, &bootstrap_command(f, seq))?;
        bus.recv(msg, f, seq)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{BootstrapReplyError::*, Error::*, GraphicsFalcon::*, *};
    fn pkt(flags: u8, seq: u8, status: u32, id: u8) -> [u8; 16] {
        let mut p = [8, 16, flags, seq, 0, 0, 0, 0, 0, 0, 0, 0, id, 0, 0, 0];
        le::idx::put_u32(&mut p, 8, status);
        p
    }
    struct Sec2 {
        mem: [u8; 256],
        pos: usize,
        r: [u32; 4],
        status: u32,
        started: u8,
    }
    impl Sec2 {
        fn run(polls: usize, setup: impl FnOnce(&mut Self)) -> (Result<(), Error>, Self, usize) {
            let mut c = Self {
                mem: [0; 256],
                pos: 0,
                r: [EMEM_BASE, EMEM_BASE, EMEM_BASE + 0xa0, EMEM_BASE + 0x80],
                status: 0,
                started: 0,
            };
            c.mem[0x80..0x98].copy_from_slice(&[
                1, 32, 0, 0, 0, 2, 0, 0, 0, 0, 0, 1, 0x80, 0, 0, 0, 0x80, 0, 0, 1, 0x80, 0, 0, 1,
            ]);
            let mut waits = 0;
            setup(&mut c);
            (bootstrap_graphics(&mut c, polls, || waits += 1), c, waits)
        }
    }
    impl RegisterIo for Sec2 {
        fn read32(&mut self, off: u32) -> Result<u32, NvStatus> {
            Ok(match off {
                CMD_HEAD => self.r[0],
                CMD_TAIL => self.r[1],
                MSG_HEAD => self.r[2],
                MSG_TAIL => self.r[3],
                EMEM_DATA => {
                    self.pos += 4;
                    le::idx::u32(&self.mem, self.pos - 4)
                }
                _ => return Err(NvStatus::INVALID_ARGUMENT),
            })
        }
        fn write32(&mut self, off: u32, val: u32) -> Result<(), NvStatus> {
            match off {
                MSG_TAIL => self.r[3] = val,
                EMEM_CTRL => self.pos = (val & 0xffff) as usize,
                EMEM_DATA => {
                    le::idx::put_u32(&mut self.mem, self.pos, val);
                    self.pos += 4;
                }
                CMD_HEAD => {
                    let (start, id) = ((val - 16 - EMEM_BASE) as usize, 2 + self.started);
                    assert_eq!(&self.mem[start..start + 16], &pkt(3, self.started, 0, id));
                    let m = (self.r[2] - EMEM_BASE) as usize;
                    self.mem[m..m + 16].copy_from_slice(&pkt(0, self.started, self.status, id));
                    self.started += 1;
                    self.r = [val, val, self.r[2] + 16, self.r[3]];
                }
                _ => return Err(NvStatus::INVALID_ARGUMENT),
            }
            Ok(())
        }
    }
    #[test]
    fn command_and_reply_validate_fields() {
        for (f, id) in [(Fecs, 2), (Gpccs, 3)] {
            assert_eq!(bootstrap_command(f, 11), pkt(3, 11, 0, id));
            let mut r = pkt(0, 11, 0, id);
            assert_eq!(check_bootstrap_reply(&r, f, 11), Ok(()));
            assert_eq!(check_bootstrap_reply(&r, f, 12), Err(UnexpectedReply));
            r[8] = 5;
            assert_eq!(check_bootstrap_reply(&r, f, 11), Err(Firmware(5)));
            r[12] ^= 1;
            assert_eq!(check_bootstrap_reply(&r, f, 11), Err(UnexpectedReply));
        }
    }
    #[test]
    fn sec2_bootstrap_wrap_and_error_paths() {
        const B: u32 = EMEM_BASE;
        let (r, c, _) = Sec2::run(10, |_| {});
        assert_eq!((r, c.started, c.r[3]), (Ok(()), 2, c.r[2]));
        let (r, c, _) = Sec2::run(10, |c| c.mem[0x85] = 3);
        assert_eq!((r, c.started, c.r[3]), (Err(Malformed), 0, B + 0x80));
        assert_eq!(Sec2::run(2, |c| c.r[2] = c.r[3]).0, Err(Timeout));
        for bad in [u32::MAX, 0xbad0_0000] {
            let (r, _, w) = Sec2::run(2, |c| (c.r[2], c.r[3]) = (bad, bad));
            assert_eq!((r, w), (Err(Malformed), 0));
        }
        for (sz, want) in [(32, Err(Malformed)), (36, Ok(()))] {
            assert_eq!(Sec2::run(10, |c| c.mem[0x8c] = sz).0, want);
        }
        let (r, c, _) = Sec2::run(10, |c| (c.mem[0x8c], c.r[0], c.r[1]) = (52, B + 36, B + 36));
        assert_eq!((r, c.started, le::idx::u32(&c.mem, 36)), (Ok(()), 2, 0x400));
        let (r, c, _) = Sec2::run(10, |c| c.status = 7);
        assert_eq!((r, c.r[3]), (Err(Rejected(Firmware(7))), B + 0xa0));
    }
}
