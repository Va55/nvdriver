//! GSP-RM CPU Sequencer (`GSP_RUN_CPU_SEQUENCER`, event `0x1002`) opcode stream
//! decoder and `RegisterIo` executor for Turing, Ampere, Ada, Hopper, and Blackwell.
//!
//! During GSP-RM boot (`BootPhase::RegistrySent`), GSP-RM sends a packed stream of
//! `GSP_SEQ_BUF_OPCODE_*` commands for the CPU host to execute privileged BAR0
//! register writes, read-modify-writes, polls, delays, and Falcon/RISC-V core
//! reset/start/halt/resume operations.
use crate::gpu::bar0_poll::read32_checked;
use crate::gpu::registers::RegisterIo;
use nv_rs_abi::NvStatus;

/// `rpc_run_cpu_sequencer_v17_00` fixed header size (`0x28` bytes: `bufferSizeDWord` + `cmdIndex`
/// + `regSaveArea[8]`, verified in `_nv041260rm` `[A]`).
pub const SEQUENCER_HEADER_BYTES: usize = 0x28;
/// Number of 32-bit slots in `rpc_run_cpu_sequencer_v17_00.regSaveArea` (`0..=7`, `_nv041260rm`).
pub const REG_SAVE_AREA_LEN: usize = 8;

/// `GSP_SEQ_BUF_OPCODE` discriminants (`580.178.04` GSP-RM sequencer protocol, `_nv041260rm`).
pub mod opcode {
    pub const REG_WRITE: u32 = 0;
    pub const REG_MODIFY: u32 = 1;
    pub const REG_POLL: u32 = 2;
    pub const DELAY_US: u32 = 3;
    pub const REG_STORE: u32 = 4;
    pub const CORE_RESET: u32 = 5;
    pub const CORE_START: u32 = 6;
    pub const CORE_WAIT_FOR_HALT: u32 = 7;
    pub const CORE_RESUME: u32 = 8;
}

/// Decoded GSP CPU sequencer command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    RegWrite {
        addr: u32,
        val: u32,
    },
    RegModify {
        addr: u32,
        mask: u32,
        val: u32,
    },
    RegPoll {
        addr: u32,
        mask: u32,
        val: u32,
        timeout_us: u32,
        error: u32,
    },
    DelayUs {
        val: u32,
    },
    RegStore {
        addr: u32,
        index: u32,
    },
    CoreReset,
    CoreStart,
    CoreWaitForHalt,
    CoreResume,
}

impl Command {
    /// Returns the payload size in bytes (excluding the 4-byte opcode word).
    pub const fn payload_bytes(op: u32) -> Option<usize> {
        match op {
            opcode::REG_WRITE | opcode::REG_STORE => Some(8),
            opcode::REG_MODIFY => Some(12),
            opcode::REG_POLL => Some(20),
            opcode::DELAY_US => Some(4),
            opcode::CORE_RESET
            | opcode::CORE_START
            | opcode::CORE_WAIT_FOR_HALT
            | opcode::CORE_RESUME => Some(0),
            _ => None,
        }
    }

    /// Decodes one command from `bytes`, returning `(Command, bytes_consumed)`.
    ///
    /// Returns `NvStatus(0x25)` (`NV_ERR_INVALID_DATA`) on truncated streams matching `_nv041260rm`.
    pub fn decode(bytes: &[u8]) -> Result<(Self, usize), NvStatus> {
        if bytes.len() < 4 {
            return Err(NvStatus(0x25)); // NV_ERR_INVALID_DATA
        }
        let rd = |o: usize| crate::le::idx::u32(bytes, o);
        let op = rd(0);
        let payload = Self::payload_bytes(op).ok_or(NvStatus::INVALID_ARGUMENT)?;
        let total = 4 + payload;
        if bytes.len() < total {
            return Err(NvStatus(0x25)); // NV_ERR_INVALID_DATA
        }
        let cmd = match op {
            opcode::REG_WRITE => Self::RegWrite {
                addr: rd(4),
                val: rd(8),
            },
            opcode::REG_MODIFY => Self::RegModify {
                addr: rd(4),
                mask: rd(8),
                val: rd(12),
            },
            opcode::REG_POLL => Self::RegPoll {
                addr: rd(4),
                mask: rd(8),
                val: rd(12),
                timeout_us: rd(16),
                error: rd(20),
            },
            opcode::DELAY_US => Self::DelayUs { val: rd(4) },
            opcode::REG_STORE => Self::RegStore {
                addr: rd(4),
                index: rd(8),
            },
            opcode::CORE_RESET => Self::CoreReset,
            opcode::CORE_START => Self::CoreStart,
            opcode::CORE_WAIT_FOR_HALT => Self::CoreWaitForHalt,
            opcode::CORE_RESUME => Self::CoreResume,
            _ => return Err(NvStatus::INVALID_ARGUMENT),
        };
        Ok((cmd, total))
    }
}

/// Platform callbacks for sequencer execution beyond raw BAR0 `RegisterIo`.
pub trait SequencerHost: RegisterIo {
    fn delay_us(&mut self, us: u32);
    fn store_reg(&mut self, index: u32, value: u32) -> Result<(), NvStatus>;
    fn core_op(&mut self, op: u32) -> Result<(), NvStatus>;
}

/// Executes one decoded sequencer command matching `_nv041260rm` (`kgspRunCpuSequencer`).
fn execute_command(host: &mut impl SequencerHost, cmd: Command) -> Result<(), NvStatus> {
    match cmd {
        Command::RegWrite { addr, val } => host.write32(addr, val)?,
        Command::RegModify { addr, mask, val } => {
            // Exact `_nv041260rm` semantics: `(~mask & cur) | val` (val is not masked).
            // Fail closed on PRI faults / bus loss so corrupted words are never written back.
            let cur = read32_checked(host, addr)?;
            host.write32(addr, (cur & !mask) | val)?;
        }
        Command::RegPoll {
            addr,
            mask,
            val,
            timeout_us,
            error: _,
        } => {
            // Exact `kgspExecuteSequencerBuffer_IMPL` + `timeoutSet`:
            // `(mask & cur) == val`; `timeout_us == 0` uses default GPU timeout (4s).
            let budget_us = if timeout_us == 0 {
                4_000_000u32
            } else {
                timeout_us.min(10_000_000)
            };
            let mut elapsed_us = 0u32;
            let mut matched = false;
            loop {
                if (read32_checked(host, addr)? & mask) == val {
                    matched = true;
                    break;
                }
                if elapsed_us >= budget_us {
                    break;
                }
                let step = if elapsed_us < 1_000 { 1 } else { 10 };
                let wait = step.min(budget_us - elapsed_us);
                host.delay_us(wait);
                elapsed_us = elapsed_us.saturating_add(wait);
            }
            if !matched {
                return Err(NvStatus(0x65)); // NV_ERR_TIMEOUT
            }
        }
        Command::DelayUs { val } => host.delay_us(val),
        Command::RegStore { addr, index } => {
            // Exact `_nv041260rm` bounds check: `if (7 < index) return 0x1f;`
            if index as usize >= REG_SAVE_AREA_LEN {
                return Err(NvStatus::INVALID_ARGUMENT);
            }
            // Keep raw read for `regSaveArea`: saved BAR0 words may legitimately equal any 32-bit pattern.
            let v = host.read32(addr)?;
            host.store_reg(index, v)?;
        }
        Command::CoreReset => host.core_op(opcode::CORE_RESET)?,
        Command::CoreStart => host.core_op(opcode::CORE_START)?,
        Command::CoreWaitForHalt => host.core_op(opcode::CORE_WAIT_FOR_HALT)?,
        Command::CoreResume => host.core_op(opcode::CORE_RESUME)?,
    }
    Ok(())
}

/// Executes `cmd_count` packed sequencer commands from `stream`.
pub fn execute_stream(
    host: &mut impl SequencerHost,
    stream: &[u8],
    cmd_count: u32,
) -> Result<u32, NvStatus> {
    let mut offset = 0usize;
    let mut executed = 0u32;
    while executed < cmd_count && offset < stream.len() {
        let (cmd, consumed) = Command::decode(&stream[offset..])?;
        offset += consumed;
        execute_command(host, cmd)?;
        executed += 1;
    }
    Ok(executed)
}

/// Executes a full `rpc_run_cpu_sequencer_v17_00` (`GSP_RUN_CPU_SEQUENCER`, event `0x1002`)
/// payload matching `_nv041260rm` (`kgspRunCpuSequencer` `[A]`).
///
/// Layout:
/// - `+0x00`: `buffer_size_dword: u32` (must be `!= 0`, else `NV_ERR_INVALID_STATE = 0x40`)
/// - `+0x04`: `cmd_index: u32` (dword count to execute; must be `< buffer_size_dword`, else `0x25`)
/// - `+0x08..+0x28`: `reg_save_area: [u32; 8]`
/// - `+0x28..`: `command_buffer: [u32; cmd_index]`
pub fn execute_rpc_sequencer(
    host: &mut impl SequencerHost,
    payload: &[u8],
) -> Result<u32, NvStatus> {
    if payload.len() < SEQUENCER_HEADER_BYTES {
        return Err(NvStatus(0x25)); // NV_ERR_INVALID_DATA
    }
    let rd = |o: usize| crate::le::idx::u32(payload, o);
    let buffer_size_dword = rd(0);
    if buffer_size_dword == 0 {
        return Err(NvStatus(0x40)); // NV_ERR_INVALID_STATE
    }
    let cmd_index = rd(4);
    if cmd_index >= buffer_size_dword {
        return Err(NvStatus(0x25)); // NV_ERR_INVALID_DATA
    }
    let stream_bytes = (cmd_index as usize).checked_mul(4).ok_or(NvStatus(0x25))?;
    let stream_end = SEQUENCER_HEADER_BYTES
        .checked_add(stream_bytes)
        .ok_or(NvStatus(0x25))?;
    if payload.len() < stream_end {
        return Err(NvStatus(0x25)); // NV_ERR_INVALID_DATA
    }
    let stream = &payload[SEQUENCER_HEADER_BYTES..stream_end];
    let mut offset = 0usize;
    let mut executed = 0u32;
    while offset < stream.len() {
        let (cmd, consumed) = Command::decode(&stream[offset..])?;
        offset += consumed;
        execute_command(host, cmd)?;
        executed += 1;
    }
    Ok(executed)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::collections::BTreeMap;
    use std::vec::Vec;

    struct FakeHost {
        regs: BTreeMap<u32, u32>,
        stored: BTreeMap<u32, u32>,
        core_ops: Vec<u32>,
        delays: u32,
    }

    impl FakeHost {
        fn new() -> Self {
            Self {
                regs: BTreeMap::new(),
                stored: BTreeMap::new(),
                core_ops: Vec::new(),
                delays: 0,
            }
        }
    }

    impl RegisterIo for FakeHost {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(self.regs.get(&offset).copied().unwrap_or(0))
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.regs.insert(offset, value);
            Ok(())
        }
    }

    impl SequencerHost for FakeHost {
        fn delay_us(&mut self, us: u32) {
            self.delays += us;
        }
        fn store_reg(&mut self, index: u32, value: u32) -> Result<(), NvStatus> {
            self.stored.insert(index, value);
            Ok(())
        }
        fn core_op(&mut self, op: u32) -> Result<(), NvStatus> {
            self.core_ops.push(op);
            Ok(())
        }
    }

    #[test]
    fn executes_write_modify_poll_delay_store_and_core_ops() {
        let mut buf = Vec::new();
        let push = |v: &mut Vec<u8>, w: u32| v.extend_from_slice(&w.to_le_bytes());
        // 1. REG_WRITE 0x110040 = 0x1234_00ff
        push(&mut buf, opcode::REG_WRITE);
        push(&mut buf, 0x110040);
        push(&mut buf, 0x1234_00ff);
        // 2. REG_MODIFY 0x110040 mask=0xff val=0x5a -> 0x1234_005a
        push(&mut buf, opcode::REG_MODIFY);
        push(&mut buf, 0x110040);
        push(&mut buf, 0x0000_00ff);
        push(&mut buf, 0x0000_005a);
        // 3. REG_POLL 0x110040 mask=0xff val=0x5a timeout=10 err=0x65
        push(&mut buf, opcode::REG_POLL);
        push(&mut buf, 0x110040);
        push(&mut buf, 0x0000_00ff);
        push(&mut buf, 0x0000_005a);
        push(&mut buf, 10);
        push(&mut buf, 0x65);
        // 4. DELAY_US 25
        push(&mut buf, opcode::DELAY_US);
        push(&mut buf, 25);
        // 5. REG_STORE 0x110040 -> idx 2
        push(&mut buf, opcode::REG_STORE);
        push(&mut buf, 0x110040);
        push(&mut buf, 2);
        // 6. CORE_RESET + CORE_START
        push(&mut buf, opcode::CORE_RESET);
        push(&mut buf, opcode::CORE_START);

        let mut host = FakeHost::new();
        let n = execute_stream(&mut host, &buf, 7).unwrap();
        assert_eq!(n, 7);
        assert_eq!(host.regs[&0x110040], 0x1234_005a);
        assert_eq!(host.stored[&2], 0x1234_005a);
        assert_eq!(host.delays, 25);
        assert_eq!(host.core_ops, &[opcode::CORE_RESET, opcode::CORE_START]);
    }

    #[test]
    fn poll_timeout_always_returns_nv_err_timeout() {
        let mut buf = Vec::new();
        // Even with non-zero error=0x40 in the command, `_nv041260rm` returns 0x65 (NV_ERR_TIMEOUT).
        for w in [opcode::REG_POLL, 0x110040, 1, 1, 3, 0x40] {
            buf.extend_from_slice(&w.to_le_bytes());
        }
        let mut host = FakeHost::new();
        assert_eq!(execute_stream(&mut host, &buf, 1), Err(NvStatus(0x65)));
        assert_eq!(host.delays, 3);
    }

    #[test]
    fn execute_rpc_sequencer_matches_nv041260rm_header_and_semantics() {
        let mut payload = Vec::new();
        let push = |v: &mut Vec<u8>, w: u32| v.extend_from_slice(&w.to_le_bytes());
        // Build command stream (7 dwords): REG_WRITE (3) + REG_MODIFY (4)
        let mut cmds = Vec::new();
        push(&mut cmds, opcode::REG_WRITE);
        push(&mut cmds, 0x110040);
        push(&mut cmds, 0x1234_00ff);
        // REG_MODIFY with unmasked high bit in val: (~0xff & 0x1234_00ff) | 0x8000_005a
        push(&mut cmds, opcode::REG_MODIFY);
        push(&mut cmds, 0x110040);
        push(&mut cmds, 0x0000_00ff);
        push(&mut cmds, 0x8000_005a);

        let cmd_dwords = (cmds.len() / 4) as u32;
        push(&mut payload, cmd_dwords + 1); // bufferSizeDWord > cmdIndex
        push(&mut payload, cmd_dwords); // cmdIndex
        for _ in 0..REG_SAVE_AREA_LEN {
            push(&mut payload, 0); // regSaveArea[8]
        }
        payload.extend_from_slice(&cmds);

        let mut host = FakeHost::new();
        assert_eq!(execute_rpc_sequencer(&mut host, &payload), Ok(2));
        assert_eq!(host.regs[&0x110040], 0x9234_005a);

        // bufferSizeDWord == 0 -> NV_ERR_INVALID_STATE (0x40)
        let mut zero_hdr = [0u8; SEQUENCER_HEADER_BYTES];
        assert_eq!(
            execute_rpc_sequencer(&mut host, &zero_hdr),
            Err(NvStatus(0x40))
        );
        // cmdIndex >= bufferSizeDWord -> NV_ERR_INVALID_DATA (0x25)
        zero_hdr[0..4].copy_from_slice(&4u32.to_le_bytes());
        zero_hdr[4..8].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(
            execute_rpc_sequencer(&mut host, &zero_hdr),
            Err(NvStatus(0x25))
        );
        // REG_STORE with index == 8 -> NV_ERR_INVALID_ARGUMENT (0x1f)
        let mut bad_store = Vec::new();
        for w in [opcode::REG_STORE, 0x110040, 8] {
            push(&mut bad_store, w);
        }
        assert_eq!(
            execute_stream(&mut host, &bad_store, 1),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn reg_modify_and_reg_poll_fail_closed_on_pri_fault_and_bus_loss() {
        struct CountingHost {
            read_val: u32,
            writes: Vec<(u32, u32)>,
            stored: BTreeMap<u32, u32>,
            reads: u32,
            delays: u32,
        }

        impl RegisterIo for CountingHost {
            fn read32(&mut self, _offset: u32) -> Result<u32, NvStatus> {
                self.reads += 1;
                Ok(self.read_val)
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.writes.push((offset, value));
                Ok(())
            }
        }

        impl SequencerHost for CountingHost {
            fn delay_us(&mut self, us: u32) {
                self.delays += us;
            }
            fn store_reg(&mut self, index: u32, value: u32) -> Result<(), NvStatus> {
                self.stored.insert(index, value);
                Ok(())
            }
            fn core_op(&mut self, _op: u32) -> Result<(), NvStatus> {
                Ok(())
            }
        }

        let push = |v: &mut Vec<u8>, w: u32| v.extend_from_slice(&w.to_le_bytes());

        for bad in [u32::MAX, 0xbad0_0000, 0xbadf_5040] {
            // 1. REG_MODIFY must return INVALID_STATE and issue zero BAR0 writes.
            let mut modify_buf = Vec::new();
            for w in [opcode::REG_MODIFY, 0x110040, 0x0000_00ff, 0x0000_005a] {
                push(&mut modify_buf, w);
            }
            let mut host = CountingHost {
                read_val: bad,
                writes: Vec::new(),
                stored: BTreeMap::new(),
                reads: 0,
                delays: 0,
            };
            assert_eq!(
                execute_stream(&mut host, &modify_buf, 1),
                Err(crate::rmapi::status::INVALID_STATE)
            );
            assert_eq!(host.reads, 1);
            assert!(host.writes.is_empty());

            // 2. REG_POLL must fail immediately with INVALID_STATE and zero delay even when
            // `(bad & mask) == val` (would falsely succeed) or when it differs (would spin until timeout).
            for (mask, val) in [(0x0000_00ff, bad & 0x0000_00ff), (0x0000_00ff, 0x0000_005a)] {
                let mut poll_buf = Vec::new();
                for w in [opcode::REG_POLL, 0x110040, mask, val, 10_000, 0x65] {
                    push(&mut poll_buf, w);
                }
                let mut host = CountingHost {
                    read_val: bad,
                    writes: Vec::new(),
                    stored: BTreeMap::new(),
                    reads: 0,
                    delays: 0,
                };
                assert_eq!(
                    execute_stream(&mut host, &poll_buf, 1),
                    Err(crate::rmapi::status::INVALID_STATE)
                );
                assert_eq!(host.reads, 1);
                assert_eq!(host.delays, 0);
            }

            // 3. REG_STORE preserves raw values verbatim into regSaveArea.
            let mut store_buf = Vec::new();
            for w in [opcode::REG_STORE, 0x110040, 3] {
                push(&mut store_buf, w);
            }
            let mut host = CountingHost {
                read_val: bad,
                writes: Vec::new(),
                stored: BTreeMap::new(),
                reads: 0,
                delays: 0,
            };
            assert_eq!(execute_stream(&mut host, &store_buf, 1), Ok(1));
            assert_eq!(host.stored.get(&3), Some(&bad));
        }
    }
}
