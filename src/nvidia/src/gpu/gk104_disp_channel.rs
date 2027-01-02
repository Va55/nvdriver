//! GK104 EVO v2.1 display setup and core channel submission.
//!
//! Offline clean-room `#![no_std]` module — nothing calls it yet, and Kepler
//! runtime admission remains fail-closed (`-EOPNOTSUPP`).
//!
//! Supervisor/awaken IRQ offsets reuse [`super::evo_pushbuf::irq_regs`] and
//! framebuffer flushes reuse [`super::ga10x_gsp::UFLUSH_FB_FLUSH`]. Kepler R470
//! (`470.256.02`) display channel REA has not yet been performed; the EVO v2.1
//! instance block, RAMHT, display takeover, and core pushbuffer sequences follow
//! MIT-licensed `nouveau` (`engine/disp/gf119.c`, `nv50.c`,
//! `engine/dma/usergf119.c`, `core/ramht.c`, and `dispnv50/disp.c`).
//!
//! The caller provides VRAM for the display instance block
//! ([`INSTANCE_BYTES`], aligned to it) and the core push buffer
//! ([`PUSH_BYTES`], aligned to it). A core channel whose activation fails is
//! stopped again by [`CoreChannel::start`].

use nv_rs_abi::NvStatus;

use crate::rmapi::status::{INVALID_ARGUMENT, NO_MEMORY};

use super::bar0_poll::{poll_register, read32_checked};
use super::evo_pushbuf::irq_regs::{
    NV_PDISP_DSI_RM_INTR_EN0_AWAKEN, NV_PDISP_DSI_RM_INTR_EN0_SV, NV_PDISP_DSI_RM_INTR_MSK_AWAKEN,
    NV_PDISP_DSI_RM_INTR_SV,
};
use super::ga10x_gsp::UFLUSH_FB_FLUSH;
use super::registers::RegisterIo;

pub const INSTANCE_BYTES: u64 = 0x1_0000;
pub const PUSH_BYTES: u64 = 0x1000;

/// Offset of the object lookup table in the instance block, and its slots.
const RAMHT_OFFSET: u64 = 0;
const RAMHT_BITS: u32 = 9;
const RAMHT_SLOTS: usize = 1 << RAMHT_BITS;
/// Framebuffer descriptors follow the table.
const CTXDMA_OFFSET: u64 = 0x1000;
const CTXDMA_STRIDE: u64 = 0x20;
pub const CTXDMA_MAX: usize = 8;
/// VRAM target, small pages, pitch layout.
const CTXDMA_VRAM_PITCH: u32 = 0x0000_0049;
const CORE_CHANNEL: u32 = 0;

/// Target bits of an instance or push buffer address in VRAM.
const INST_TARGET_VRAM: u32 = 0x9;
const PUSH_TARGET_VRAM: u32 = 0x1;

/// Usable dwords of the push buffer: hardware cannot use the last 12.
const PUSH_WORDS: u32 = (PUSH_BYTES as u32 / 4) - 1 - 12;
const PUSH_JUMP_TO_START: u32 = 1 << 29;

/// GK104 EVO v2.1 display instance, core channel, and output registers.
pub const NV_PDISP_DSI_INST: u32 = 0x0061_0010;
pub const NV_PDISP_CHNCTL_CORE: u32 = 0x0061_0490;
pub const NV_PDISP_CHNPB_CORE: u32 = 0x0061_0494;
pub const NV_PDISP_EVO_CORE_PUT: u32 = 0x0064_0000;
pub const NV_PDISP_EVO_CORE_GET: u32 = 0x0064_0004;
pub const NV_PDISP_HEAD_STRIDE: u32 = 0x0800;
pub(crate) const NV_PDISP_OUTPUTS: u32 = 0x0061_2004;
const NV_PDISP_VBIOS_RELEASE: u32 = 0x0061_94e8;
const NV_PDISP_UNDERFLOW: u32 = 0x0061_6308;

const SUPERVISOR_ENABLE: u32 = 0x0000_0307;
const VBIOS_OWNS_DISPLAY: u32 = 0x0000_0100;

/// Register reads before giving up: about `nouveau`'s 2 s at roughly 1 us a read.
#[cfg(not(test))]
const POLLS: u32 = 2_000_000;
#[cfg(test)]
const POLLS: u32 = 256;

/// VRAM writes by physical address (through `PRAMIN` or `BAR1`).
pub trait DisplayMemory {
    fn write32(&mut self, address: u64, value: u32) -> Result<(), NvStatus>;
}

fn address_word(base: u64, alignment: u64, target: u32) -> Result<u32, NvStatus> {
    if base == 0 || !base.is_multiple_of(alignment) {
        return Err(INVALID_ARGUMENT);
    }
    let shifted = u32::try_from(base >> 8).map_err(|_| INVALID_ARGUMENT)?;
    Ok(shifted | target)
}

fn mask(io: &mut impl RegisterIo, reg: u32, clear: u32, set: u32) -> Result<(), NvStatus> {
    let val = read32_checked(io, reg)?;
    io.write32(reg, (val & !clear) | set)
}

fn copy_reg(io: &mut impl RegisterIo, from: u32, to: u32) -> Result<(), NvStatus> {
    let value = read32_checked(io, from)?;
    io.write32(to, value)
}

fn poll(io: &mut impl RegisterIo, reg: u32, done: impl FnMut(u32) -> bool) -> Result<(), NvStatus> {
    poll_register(io, reg, POLLS, 0, |_| {}, done).map(|_| ())
}

/// `nouveau` `nvkm_ramht_hash` for a 512-slot table.
fn ramht_hash(channel: u32, mut handle: u32) -> usize {
    let mut hash = 0;
    while handle != 0 {
        hash ^= handle & (RAMHT_SLOTS as u32 - 1);
        handle >>= RAMHT_BITS;
    }
    ((hash ^ (channel << (RAMHT_BITS - 4))) as usize) % RAMHT_SLOTS
}

/// The display instance block: the object table and framebuffer descriptors.
pub struct DisplayInstance {
    base: u64,
    handles: [u32; CTXDMA_MAX],
    slots: [u16; CTXDMA_MAX],
    count: usize,
}

impl DisplayInstance {
    /// Clears the object table of the block at `base`.
    pub fn new(memory: &mut impl DisplayMemory, base: u64) -> Result<Self, NvStatus> {
        address_word(base, INSTANCE_BYTES, 0)?;
        for slot in 0..RAMHT_SLOTS as u64 * 2 {
            memory.write32(base + RAMHT_OFFSET + slot * 4, 0)?;
        }
        Ok(Self {
            base,
            handles: [0; CTXDMA_MAX],
            slots: [0; CTXDMA_MAX],
            count: 0,
        })
    }

    pub const fn base(&self) -> u64 {
        self.base
    }

    /// Makes `bytes` of VRAM at `start` known to the core channel as `handle`.
    /// Both `start` and `bytes` must be 256-byte aligned (hardware CTXDMA
    /// start/limit granule). A call that fails after its first write still uses
    /// up its descriptor and table slot, and its handle stays bound: the table
    /// entry may be live. Recover by rebuilding the instance with [`Self::new`],
    /// which clears the table.
    pub fn bind_framebuffer(
        &mut self,
        memory: &mut impl DisplayMemory,
        handle: u32,
        start: u64,
        bytes: u64,
    ) -> Result<(), NvStatus> {
        let bound = &self.handles[..self.count];
        if handle == 0
            || bound.contains(&handle)
            || bytes == 0
            || !start.is_multiple_of(0x100)
            || !bytes.is_multiple_of(0x100)
        {
            return Err(INVALID_ARGUMENT);
        }
        if self.count == CTXDMA_MAX {
            return Err(NO_MEMORY);
        }
        let limit = start.checked_add(bytes - 1).ok_or(INVALID_ARGUMENT)?;
        let word = |v: u64| u32::try_from(v >> 8).map_err(|_| INVALID_ARGUMENT);
        let words = [CTXDMA_VRAM_PITCH, word(start)?, word(limit)?, 0, 0, 0];

        // Reserve the descriptor and table slot before any write. A failed write
        // may still have reached VRAM, so neither may be handed out again.
        let index = self.count;
        // Linear probing from the hash, as `nouveau` inserts.
        let mut slot = ramht_hash(CORE_CHANNEL, handle);
        while self.slots[..index].contains(&(slot as u16)) {
            slot = (slot + 1) % RAMHT_SLOTS;
        }
        self.handles[index] = handle;
        self.slots[index] = slot as u16;
        self.count += 1;

        let offset = CTXDMA_OFFSET + index as u64 * CTXDMA_STRIDE;
        for (i, &value) in words.iter().enumerate() {
            memory.write32(self.base + offset + i as u64 * 4, value)?;
        }

        let entry = self.base + RAMHT_OFFSET + slot as u64 * 8;
        // Context word: `(offset >> 4) << 13` (offset is 32-byte aligned, so `<< 9`),
        // channel id in bits 31:27, valid bit 0.
        let context = ((offset as u32) << 9) | (CORE_CHANNEL << 27) | 1;
        memory.write32(entry, handle)?;
        memory.write32(entry + 4, context)
    }
}

/// Takes the display engine over (`nouveau` `gf119_disp_init`) with every
/// display interrupt left off; see [`enable_supervisor_irq`].
pub fn init_display(io: &mut impl RegisterIo, instance: &DisplayInstance) -> Result<(), NvStatus> {
    let present = read32_checked(io, NV_PDISP_OUTPUTS)?;

    // Capabilities the engine expects to find mirrored for present heads/DACs/SORs.
    for head in 0..4 {
        if (present & (1 << head)) != 0 {
            let h = head * NV_PDISP_HEAD_STRIDE;
            for i in 0..3 {
                copy_reg(io, 0x61_6104 + h + i * 4, 0x61_01b4 + h + i * 4)?;
            }
        }
    }
    for dac in 0..4 {
        if (present & (0x10 << dac)) != 0 {
            let d = dac * NV_PDISP_HEAD_STRIDE;
            copy_reg(io, 0x61_a000 + d, 0x61_01c0 + d)?;
        }
    }
    for sor in 0..8 {
        if (present & (0x100 << sor)) != 0 {
            let s = sor * NV_PDISP_HEAD_STRIDE;
            copy_reg(io, 0x61_c000 + s, 0x63_01c4 + s)?;
        }
    }

    if (read32_checked(io, NV_PDISP_DSI_RM_INTR_SV)? & VBIOS_OWNS_DISPLAY) != 0 {
        io.write32(NV_PDISP_DSI_RM_INTR_SV, VBIOS_OWNS_DISPLAY)?;
        mask(io, NV_PDISP_VBIOS_RELEASE, 0x1, 0)?;
        poll(io, NV_PDISP_VBIOS_RELEASE, |v| (v & 0x2) == 0)?;
    }

    let inst_word = address_word(instance.base, INSTANCE_BYTES, INST_TARGET_VRAM)?;
    io.write32(NV_PDISP_DSI_INST, inst_word)?;
    io.write32(NV_PDISP_DSI_RM_INTR_MSK_AWAKEN, 0)?;
    io.write32(NV_PDISP_DSI_RM_INTR_EN0_AWAKEN, 0)?;
    io.write32(NV_PDISP_DSI_RM_INTR_EN0_SV, 0)?;

    // `nouveau` `nvkm_disp_init` then powers every present SOR up (`nv50_sor_power`).
    for sor in 0..8 {
        if (present & (0x100 << sor)) != 0 {
            power_up_sor(io, sor * NV_PDISP_HEAD_STRIDE)?;
        }
    }

    // Clear underflow reporting that some GK104 VBIOSes leave on.
    for head in 0..4 {
        if (present & (1 << head)) != 0 {
            let reg = NV_PDISP_UNDERFLOW + head * NV_PDISP_HEAD_STRIDE;
            mask(io, reg, 0x111, 0x10)?;
        }
    }
    Ok(())
}

fn power_up_sor(io: &mut impl RegisterIo, offset: u32) -> Result<(), NvStatus> {
    let control = 0x61_c004 + offset;
    let idle = |v: u32| (v & 0x8000_0000) == 0;
    poll(io, control, idle)?;
    mask(io, control, 0x8000_0001, 0x8000_0001)?;
    poll(io, control, idle)?;
    poll(io, 0x61_c030 + offset, |v| (v & 0x1000_0000) == 0)
}

/// Enables supervisor interrupts once a handler is ready to service them.
pub fn enable_supervisor_irq(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
    io.write32(NV_PDISP_DSI_RM_INTR_EN0_SV, SUPERVISOR_ENABLE)
}

/// Stops the core channel and waits for its state field (`0x001e_0000`) to clear
/// (`nouveau` `gf119_disp_core_fini`). Used when activation fails after the enable
/// write; closed-driver R470 REA is pending before any runtime wiring.
fn stop(io: &mut impl RegisterIo) -> Result<(), NvStatus> {
    let cleared = mask(io, NV_PDISP_CHNCTL_CORE, 0x10, 0)
        .and_then(|()| mask(io, NV_PDISP_CHNCTL_CORE, 0x3, 0));
    if let Err(err) = cleared {
        // The control word could not be read or updated: still try to disable
        // the channel, but report that its state is unknown.
        crate::discard::status(io.write32(NV_PDISP_CHNCTL_CORE, 0));
        return Err(err);
    }
    poll(io, NV_PDISP_CHNCTL_CORE, |v| (v & 0x001e_0000) == 0)
}

/// The running core channel. PUT and GET registers hold byte offsets.
pub struct CoreChannel {
    push: u64,
    put: u32,
}

impl CoreChannel {
    /// Starts the EVO core DMA channel (`nouveau` `gf119_disp_core_init`).
    pub fn start(
        io: &mut impl RegisterIo,
        memory: &mut impl DisplayMemory,
        push: u64,
    ) -> Result<Self, NvStatus> {
        let word = address_word(push, PUSH_BYTES, PUSH_TARGET_VRAM)?;
        // Nothing stale may be fetched before the first submission.
        for i in 0..PUSH_BYTES / 4 {
            memory.write32(push + i * 4, 0)?;
        }
        io.write32(NV_PDISP_CHNPB_CORE, word)?;
        io.write32(NV_PDISP_CHNPB_CORE + 4, 0x0001_0000)?;
        io.write32(NV_PDISP_CHNPB_CORE + 8, 0x0000_0001)?;
        let started = mask(io, NV_PDISP_CHNCTL_CORE, 0x10, 0x10)
            .and_then(|()| io.write32(NV_PDISP_EVO_CORE_PUT, 0))
            .and_then(|()| io.write32(NV_PDISP_CHNCTL_CORE, 0x0100_0013))
            .and_then(|()| poll(io, NV_PDISP_CHNCTL_CORE, |v| (v & 0x8000_0000) == 0));
        if let Err(err) = started {
            // Best-effort rollback so the channel is not left partially enabled;
            // always preserve the original activation error even if stop() fails.
            crate::discard::status(stop(io));
            return Err(err);
        }
        Ok(Self { push, put: 0 })
    }

    /// Whether the engine has fetched everything submitted: one read, no waiting
    /// (for callers that must keep their own short bound).
    pub fn is_idle(&self, io: &mut impl RegisterIo) -> Result<bool, NvStatus> {
        read32_checked(io, NV_PDISP_EVO_CORE_GET).map(|get| get == self.put * 4)
    }

    /// Waits until the engine has fetched everything submitted.
    pub fn wait_idle(&self, io: &mut impl RegisterIo) -> Result<(), NvStatus> {
        let put = self.put * 4;
        poll(io, NV_PDISP_EVO_CORE_GET, |get| get == put)
    }

    /// Flushes CPU writes to VRAM, then moves PUT.
    fn kick(&self, io: &mut impl RegisterIo, put: u32) -> Result<(), NvStatus> {
        io.write32(UFLUSH_FB_FLUSH, 1)?;
        poll(io, UFLUSH_FB_FLUSH, |v| (v & 0x3) == 0)?;
        io.write32(NV_PDISP_EVO_CORE_PUT, put * 4)
    }

    /// Appends `words` (methods and data) and starts the engine on them. Waits
    /// for earlier work first, so the whole buffer is free.
    pub fn submit(
        &mut self,
        io: &mut impl RegisterIo,
        memory: &mut impl DisplayMemory,
        words: &[u32],
    ) -> Result<(), NvStatus> {
        let len = u32::try_from(words.len()).map_err(|_| INVALID_ARGUMENT)?;
        if len == 0 || len >= PUSH_WORDS {
            return Err(INVALID_ARGUMENT);
        }
        self.wait_idle(io)?;
        if self.put + len >= PUSH_WORDS {
            memory.write32(self.push + u64::from(self.put) * 4, PUSH_JUMP_TO_START)?;
            self.kick(io, 0)?;
            self.put = 0;
            // GET must leave the end before PUT moves again, or a PUT equal to
            // GET would be ignored.
            self.wait_idle(io)?;
        }
        for (i, &word) in words.iter().enumerate() {
            memory.write32(self.push + u64::from(self.put + i as u32) * 4, word)?;
        }
        // Software PUT follows the hardware's only once the kick went out.
        self.kick(io, self.put + len)?;
        self.put += len;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::collections::BTreeMap;
    use std::vec;
    use std::vec::Vec;

    use super::*;
    use crate::rmapi::status::{INVALID_STATE, TIMEOUT};

    #[derive(Default)]
    struct Vram(BTreeMap<u64, u32>);

    impl DisplayMemory for Vram {
        fn write32(&mut self, address: u64, value: u32) -> Result<(), NvStatus> {
            self.0.insert(address, value);
            Ok(())
        }
    }

    impl Vram {
        fn at(&self, address: u64) -> u32 {
            self.0.get(&address).copied().unwrap_or(0xdead_beef)
        }
    }

    /// VRAM that refuses every write once `allowed` writes have succeeded.
    struct Flaky {
        vram: Vram,
        allowed: usize,
    }

    impl DisplayMemory for Flaky {
        fn write32(&mut self, address: u64, value: u32) -> Result<(), NvStatus> {
            if self.allowed == 0 {
                return Err(TIMEOUT);
            }
            self.allowed -= 1;
            self.vram.write32(address, value)
        }
    }

    /// Registers that read back what was written; GET follows PUT unless stuck.
    #[derive(Default)]
    struct Regs {
        values: BTreeMap<u32, u32>,
        writes: Vec<(u32, u32)>,
        stuck: bool,
        /// The channel never leaves busy while enabled.
        busy_stuck: bool,
        /// The channel keeps a pending state bit (`0x0002_0000`) set during stop.
        state_stuck: bool,
        /// Optional `(offset, value)` whose first write fails with `INVALID_STATE`.
        fail_write: Option<(u32, u32)>,
    }

    impl RegisterIo for Regs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(self.values.get(&offset).copied().unwrap_or(0))
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes.push((offset, value));
            if self.fail_write == Some((offset, value)) {
                self.fail_write = None;
                return Err(INVALID_STATE);
            }
            // The flush, VBIOS release ack, channel busy bit, and SOR power change
            // complete immediately in the mock.
            let stored = if offset == UFLUSH_FB_FLUSH {
                0
            } else if offset == NV_PDISP_VBIOS_RELEASE && (value & 0x1) == 0 {
                value & !0x2
            } else if (offset & 0xffff_c7ff) == 0x0061_c004 {
                value & 0x7fff_ffff
            } else if offset == NV_PDISP_CHNCTL_CORE {
                let mut v = value;
                if self.busy_stuck && (v & 0x3) != 0 {
                    v |= 0x8000_0000;
                }
                if self.state_stuck {
                    v = (v & !0x8000_0000) | 0x0002_0000;
                }
                v
            } else {
                value
            };
            self.values.insert(offset, stored);
            if offset == NV_PDISP_EVO_CORE_PUT && !self.stuck {
                self.values.insert(NV_PDISP_EVO_CORE_GET, value);
            }
            Ok(())
        }
    }

    const INSTANCE: u64 = 0x0100_0000;
    const PUSH: u64 = 0x0102_0000;

    #[test]
    fn framebuffer_binding_writes_descriptor_and_table_entry() {
        let mut vram = Vram::default();
        let mut instance = DisplayInstance::new(&mut vram, INSTANCE).unwrap();
        instance
            .bind_framebuffer(&mut vram, 0x10, 0x0200_0000, 0x8c_a000)
            .unwrap();
        let descriptor: Vec<u32> = (0..6).map(|i| vram.at(INSTANCE + 0x1000 + i * 4)).collect();
        assert_eq!(descriptor, [0x49, 0x2_0000, 0x2_8c9f, 0, 0, 0]);
        assert_eq!(vram.at(INSTANCE + 0x10 * 8), 0x10);
        assert_eq!(vram.at(INSTANCE + 0x10 * 8 + 4), (0x1000 << 9) | 1);

        // 0x210 hashes to 0x11; 0x11 then takes the next slot.
        instance
            .bind_framebuffer(&mut vram, 0x210, 0, 0x100)
            .unwrap();
        instance
            .bind_framebuffer(&mut vram, 0x11, 0, 0x100)
            .unwrap();
        assert_eq!(vram.at(INSTANCE + 0x11 * 8), 0x210);
        assert_eq!(vram.at(INSTANCE + 0x12 * 8), 0x11);

        // Duplicate handle, zero handle, unaligned start, zero bytes, and unaligned bytes.
        for (handle, start, bytes) in [
            (0x10, 0, 0x100),
            (0, 0, 0x100),
            (5, 0x10, 0x100),
            (5, 0, 0),
            (5, 0, 0x80),
        ] {
            assert_eq!(
                instance.bind_framebuffer(&mut vram, handle, start, bytes),
                Err(INVALID_ARGUMENT)
            );
        }
        assert!(DisplayInstance::new(&mut vram, INSTANCE + 0x1000).is_err());

        // Filling past CTXDMA_MAX returns NO_MEMORY.
        for i in 0..(CTXDMA_MAX - 3) {
            instance
                .bind_framebuffer(&mut vram, 0x100 + i as u32, 0, 0x100)
                .unwrap();
        }
        assert_eq!(
            instance.bind_framebuffer(&mut vram, 0x999, 0, 0x100),
            Err(NO_MEMORY)
        );
    }

    #[test]
    fn a_failed_binding_keeps_its_descriptor_and_slot() {
        let mut memory = Flaky {
            vram: Vram::default(),
            allowed: usize::MAX,
        };
        let mut instance = DisplayInstance::new(&mut memory, INSTANCE).unwrap();
        // Six descriptor words go through, then the table entry write fails.
        memory.allowed = 6;
        assert_eq!(
            instance.bind_framebuffer(&mut memory, 0x10, 0x0200_0000, 0x100),
            Err(TIMEOUT)
        );
        memory.allowed = usize::MAX;

        // The next framebuffer takes the next descriptor, not the uncertain one.
        instance
            .bind_framebuffer(&mut memory, 0x11, 0x0300_0000, 0x100)
            .unwrap();
        assert_eq!(memory.vram.at(INSTANCE + 0x1000 + 4), 0x2_0000);
        assert_eq!(memory.vram.at(INSTANCE + 0x1020 + 4), 0x3_0000);
        assert_eq!(memory.vram.at(INSTANCE + 0x11 * 8), 0x11);
        // The failed handle stays bound, so it cannot be bound twice.
        assert_eq!(
            instance.bind_framebuffer(&mut memory, 0x10, 0x0400_0000, 0x100),
            Err(INVALID_ARGUMENT)
        );
    }

    #[test]
    fn a_channel_that_never_goes_idle_is_stopped_and_reports_timeout() {
        let mut vram = Vram::default();
        let mut io = Regs {
            busy_stuck: true,
            ..Regs::default()
        };
        assert_eq!(
            CoreChannel::start(&mut io, &mut vram, PUSH).err(),
            Some(TIMEOUT)
        );
        // `stop` clears bit 0x10 then bits 0x3 (`gf119_disp_core_fini`).
        let last = io.writes.last().copied().expect("stop write");
        assert_eq!(last.0, NV_PDISP_CHNCTL_CORE);
        assert_eq!(last.1 & 0x13, 0);

        // Even with bit 31 clear, a pending state bit in 0x001e_0000 times out.
        let mut stuck_state = Regs {
            state_stuck: true,
            ..Regs::default()
        };
        stuck_state.values.insert(NV_PDISP_CHNCTL_CORE, 0x0002_0013);
        assert_eq!(stop(&mut stuck_state), Err(TIMEOUT));

        // Write faults on bit 0x10, PUT, or the enable write still run rollback
        // and preserve the original activation error (even if stop() also fails).
        for fail in [
            (NV_PDISP_CHNCTL_CORE, 0x10),
            (NV_PDISP_EVO_CORE_PUT, 0),
            (NV_PDISP_CHNCTL_CORE, 0x0100_0013),
        ] {
            let mut fault_io = Regs {
                fail_write: Some(fail),
                ..Regs::default()
            };
            assert_eq!(
                CoreChannel::start(&mut fault_io, &mut vram, PUSH).err(),
                Some(INVALID_STATE)
            );
            assert_eq!(fault_io.values[&NV_PDISP_CHNCTL_CORE] & 0x13, 0);
        }
        let mut both_fail_io = Regs {
            fail_write: Some((NV_PDISP_CHNCTL_CORE, 0x0100_0013)),
            state_stuck: true,
            ..Regs::default()
        };
        assert_eq!(
            CoreChannel::start(&mut both_fail_io, &mut vram, PUSH).err(),
            Some(INVALID_STATE)
        );
        assert_eq!(both_fail_io.values[&NV_PDISP_CHNCTL_CORE] & 0x13, 0);
    }

    #[test]
    fn init_leaves_display_interrupts_off_and_gates_by_present_mask() {
        let mut vram = Vram::default();
        let instance = DisplayInstance::new(&mut vram, INSTANCE).unwrap();
        let mut io = Regs::default();
        // 2 heads (bits 0..1), 0 DACs, 4 SORs (bits 8..11).
        io.values.insert(NV_PDISP_OUTPUTS, 0x0000_0f03);
        io.values.insert(0x61_c000, 0xabcd);
        // Simulate VBIOS ownership handover.
        io.values
            .insert(NV_PDISP_DSI_RM_INTR_SV, VBIOS_OWNS_DISPLAY);
        io.values.insert(NV_PDISP_VBIOS_RELEASE, 0x3);
        init_display(&mut io, &instance).unwrap();

        assert_eq!(io.values[&NV_PDISP_DSI_INST], 0x1_0009);
        assert_eq!(io.values[&NV_PDISP_DSI_RM_INTR_EN0_SV], 0);
        assert_eq!(io.values[&NV_PDISP_VBIOS_RELEASE], 0);
        assert_eq!(io.values[&0x63_01c4], 0xabcd);
        assert_eq!(io.values[&0x61_6308], 0x10);
        assert_eq!(io.values[&(0x61_6308 + NV_PDISP_HEAD_STRIDE)], 0x10);
        // Heads 2..3 are absent and must not be touched.
        assert!(!io
            .values
            .contains_key(&(0x61_6308 + 2 * NV_PDISP_HEAD_STRIDE)));
        assert!(!io
            .values
            .contains_key(&(0x61_01b4 + 2 * NV_PDISP_HEAD_STRIDE)));
        // Each present SOR was powered up.
        for sor in 0..4 {
            assert_eq!(io.values[&(0x61_c004 + sor * 0x800)], 1);
        }
        assert!(!io.values.contains_key(&0x61_e004));
        // Four SORs are present and no DAC.
        assert!(!io.values.contains_key(&0x61_01c0));
        assert!(!io.values.contains_key(&0x63_21c4));
        enable_supervisor_irq(&mut io).unwrap();
        assert_eq!(io.values[&NV_PDISP_DSI_RM_INTR_EN0_SV], 0x307);
    }

    #[test]
    fn channel_starts_submits_and_wraps() {
        let mut vram = Vram::default();
        let mut io = Regs::default();
        let mut channel = CoreChannel::start(&mut io, &mut vram, PUSH).unwrap();
        assert_eq!(io.values[&NV_PDISP_CHNPB_CORE], 0x1_0201);
        assert_eq!(vram.at(PUSH), 0);

        channel
            .submit(&mut io, &mut vram, &[0x0004_0080, 0])
            .unwrap();
        assert_eq!([vram.at(PUSH), vram.at(PUSH + 4)], [0x0004_0080, 0]);
        assert_eq!(io.values[&NV_PDISP_EVO_CORE_PUT], 8);
        assert_eq!(
            &io.writes[io.writes.len() - 2..],
            [(UFLUSH_FB_FLUSH, 1), (NV_PDISP_EVO_CORE_PUT, 8)]
        );

        // Fill to just short of the end, then one more wraps through a jump.
        let block = vec![0x11u32; 1000];
        channel.submit(&mut io, &mut vram, &block).unwrap();
        channel.submit(&mut io, &mut vram, &[0x22; 20]).unwrap();
        assert_eq!(vram.at(PUSH + 1002 * 4), PUSH_JUMP_TO_START);
        assert_eq!(vram.at(PUSH), 0x22);
        assert_eq!(io.values[&NV_PDISP_EVO_CORE_PUT], 80);
        let puts: Vec<u32> = io
            .writes
            .iter()
            .filter(|w| w.0 == NV_PDISP_EVO_CORE_PUT)
            .map(|w| w.1)
            .collect();
        assert_eq!(puts, [0, 8, 4008, 0, 80]);
    }

    #[test]
    fn a_stalled_engine_pri_fault_and_bad_requests_are_reported() {
        let mut vram = Vram::default();
        let mut io = Regs::default();
        let mut channel = CoreChannel::start(&mut io, &mut vram, PUSH).unwrap();
        assert_eq!(
            channel.submit(&mut io, &mut vram, &[]),
            Err(INVALID_ARGUMENT)
        );
        io.stuck = true;
        channel.submit(&mut io, &mut vram, &[1, 2]).unwrap();
        assert_eq!(channel.submit(&mut io, &mut vram, &[3]), Err(TIMEOUT));
        assert!(CoreChannel::start(&mut io, &mut vram, PUSH + 8).is_err());

        // PRI fault aborts polling immediately with INVALID_STATE.
        io.values.insert(NV_PDISP_EVO_CORE_GET, 0xbadf_1100);
        assert_eq!(channel.is_idle(&mut io), Err(INVALID_STATE));
        assert_eq!(channel.wait_idle(&mut io), Err(INVALID_STATE));
    }
}
