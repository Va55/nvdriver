//! GV100 PMU class interrupt service after a light-secure start.
//!
//! Original chain: the class function _nv052477rm (vtable +408, called by
//! the interrupt dispatcher with a record naming engine 0xe) -> PMU+290
//! _nv052485rm -> PMU+288 _nv052510rm:
//!
//! 1. nothing when the kernel-side state word is 0 (_nv051829rm), when GPU
//!    bytes +917, +918, +919 or +926 are set or GPU+915 is clear;
//! 2. pending = IRQSTAT & IRQMASK & IRQDEST (_nv028663rm); zero: done;
//! 3. bit 5: state dump, then 0x10a16c rewritten with bit 31 clear
//!    (_nv052467rm);
//! 4. bit 6: MAILBOX0 is read.  0xfeedfeed: it is cleared and no message is
//!    read.  Otherwise the transport's message function runs (_nv052479rm ->
//!    _nv052433rm; PMU+438 is clear on this chip, so never deferred): the
//!    INIT branch while the PMU is not initialised, else the message loop
//!    until the queue is empty or a message is rejected;
//! 5. bit 4: the halt function PMU+2a0 (_nv052476rm; left to the provider);
//! 6. IRQSCLR = pending (_nv052215rm);
//! 7. when the message function ran: head and tail of the message queue; if
//!    they differ, IRQSSET = 0x40 so that the interrupt is raised again;
//! 8. the pending word once more: it is the function's result.
//!
//! Step 7 after a first message that was not an accepted INIT calls a null
//! function pointer in the original (the message queue is built by the INIT
//! handler); that case is refused here after the IRQSCLR write.
//!
//! Compared with 152 rows of original instructions (kinds S, I, P, R of the
//! service oracle).  The accesses of an empty pass equal transcript lines
//! 147617-147628, those of the INIT pass lines 147603-147608.
use super::pmu_fbq::{Io, Transport, MSGQ_HEAD, MSGQ_TAIL};
use nv_rs_abi::NvStatus;

pub const IRQSSET: u32 = 0x10_a000;
pub const IRQSCLR: u32 = 0x10_a004;
pub const IRQSTAT: u32 = 0x10_a008;
pub const IRQMASK: u32 = 0x10_a018;
pub const IRQDEST: u32 = 0x10_a01c;
pub const MAILBOX0: u32 = 0x10_a094;
pub const EXTERNAL_ERROR: u32 = 0x10_a16c;
pub const BIT_HALT: u32 = 0x10;
pub const BIT_EXTERNAL_ERROR: u32 = 0x20;
pub const BIT_MESSAGE: u32 = 0x40;
pub const MAILBOX_MARKER: u32 = 0xfeed_feed;
pub const DUMP_KIND: u32 = 1;
pub const INVALID_STATE: NvStatus = NvStatus(0x40);

/// Kernel-side state word (PMU+b08 object, +80).
pub const STATE_NONE: u32 = 0;
pub const STATE_STARTED: u32 = 2;
pub const STATE_INIT_FAILED: u32 = 3;
pub const STATE_INIT_DONE: u32 = 4;

/// What the service tests before touching the Falcon.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Gate {
    /// 0: the PMU was not started (or was unloaded): nothing is serviced.
    pub kernel_state: u32,
    pub gpu_915: bool,
    pub gpu_917: bool,
    /// The 16-bit word GPU+918 (bytes +918 and +919).
    pub gpu_918: u16,
    pub gpu_926: bool,
}

impl Gate {
    /// A GPU that is present and running, with the PMU started.
    pub const fn running(kernel_state: u32) -> Self {
        Self {
            kernel_state,
            gpu_915: true,
            gpu_917: false,
            gpu_918: 0,
            gpu_926: false,
        }
    }

    fn open(&self) -> bool {
        self.kernel_state != STATE_NONE
            && !self.gpu_917
            && self.gpu_918 == 0
            && !self.gpu_926
            && self.gpu_915
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Pass {
    /// The pending word the pass serviced.
    pub pending: u32,
    /// The pending word read at the end: the original's result.
    pub after: u32,
    /// The status of the INIT handler when this pass consumed INIT.
    pub init: Option<NvStatus>,
    /// The mailbox held the marker: it was cleared, no message was read.
    pub marker: bool,
    /// Messages were left in the queue and the interrupt was raised again.
    pub raised_again: bool,
}

fn pending<S: Io>(io: &mut S) -> Result<u32, NvStatus> {
    let status = io.read32(IRQSTAT)?;
    let mask = io.read32(IRQMASK)?;
    let dest = io.read32(IRQDEST)?;
    // Replacement guard: masking a BAR0 fault can turn it into a plausible
    // HALT. Check the raw words before dispatching or acknowledging anything.
    if [status, mask, dest]
        .into_iter()
        .any(super::bar0_poll::is_pri_fault_word)
    {
        return Err(super::stage::GPU_IS_LOST);
    }
    Ok(dest & status & mask)
}

fn dispatch_before_halt<S: Io>(
    io: &mut S,
    transport: &mut Transport,
    reply: &mut [u8],
    pass: &mut Pass,
) -> Result<bool, NvStatus> {
    if pass.pending & BIT_EXTERNAL_ERROR != 0 {
        io.state_dump(DUMP_KIND)?;
        let value = io.read32(EXTERNAL_ERROR)?;
        // stock divergence SD-5333: fail closed on PRI faults/bus-loss before rewriting.
        if super::bar0_poll::is_pri_fault_word(value) {
            return Err(super::stage::GPU_IS_LOST);
        }
        io.write32(EXTERNAL_ERROR, value & 0x7fff_ffff)?;
    }
    let mut serviced = false;
    if pass.pending & BIT_MESSAGE != 0 {
        let mailbox = io.read32(MAILBOX0)?;
        // stock divergence SD-5333: fail closed on PRI faults/bus-loss before clearing or dispatching.
        if super::bar0_poll::is_pri_fault_word(mailbox) {
            return Err(super::stage::GPU_IS_LOST);
        }
        if mailbox == MAILBOX_MARKER {
            io.write32(MAILBOX0, 0)?;
            pass.marker = true;
        } else {
            serviced = true;
            if transport.is_ready() {
                transport.receive(io, reply)?;
            } else {
                pass.init = Some(transport.receive_init(io)?);
            }
        }
    }
    Ok(serviced)
}

/// One call of the class's interrupt service.  `reply` receives the reply of
/// the request the transport is waiting for, as in `Transport::receive`.
pub fn service<S: Io>(
    io: &mut S,
    transport: &mut Transport,
    gate: &Gate,
    reply: &mut [u8],
) -> Result<Pass, NvStatus> {
    let mut pass = Pass::default();
    if !gate.open() {
        return Ok(pass);
    }
    if transport.has_failed()
        || !matches!(gate.kernel_state, STATE_STARTED | STATE_INIT_DONE)
        || (gate.kernel_state == STATE_INIT_DONE) != transport.is_ready()
    {
        return Err(INVALID_STATE);
    }
    pass.pending = pending(io)?;
    if pass.pending == 0 {
        return Ok(pass);
    }
    // _nv052510rm tests the saved HALT bit independently of MESSAGE's
    // result. Attempt the callback once, preserving the first error and
    // withholding IRQSCLR on failure. Only the runtime CPUCTL check can
    // establish a halt for the wake margin and one-shot ICD dump.
    let dispatch = dispatch_before_halt(io, transport, reply, &mut pass);
    let halt = if pass.pending & BIT_HALT != 0 {
        io.halted()
    } else {
        Ok(())
    };
    transport.pass_halt_err = halt.err();
    let serviced = dispatch?;
    halt?;
    io.write32(IRQSCLR, pass.pending)?;
    if serviced {
        if !transport.is_ready() {
            // The original calls through the unbuilt message queue here.
            return Err(INVALID_STATE);
        }
        let head = io.read32(MSGQ_HEAD)?;
        let tail = io.read32(MSGQ_TAIL)?;
        // stock divergence SD-5333: fail closed on PRI faults/bus-loss before re-raising BIT_MESSAGE.
        if [head, tail]
            .into_iter()
            .any(super::bar0_poll::is_pri_fault_word)
        {
            return Err(super::stage::GPU_IS_LOST);
        }
        if head != tail {
            io.write32(IRQSSET, BIT_MESSAGE)?;
            pass.raised_again = true;
        }
    }
    pass.after = pending(io)?;
    Ok(pass)
}

#[cfg(test)]
#[path = "pmu_irq_service_tests.rs"]
pub(crate) mod tests;
