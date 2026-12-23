//! Bounded first INIT verification for the authenticated GP107 PMU.
//!
//! The transaction owns the firmware, framebuffer bytes, register lock and DMA
//! mappings. It stages an instance block and a zeroed framebuffer surface before
//! calling the Load routine in NVIDIA's driver. A successful probe still stops the Falcon before
//! the caller starts ACR unload or restores any VRAM.

use super::{pmu_fbq, pmu_irq_service, pmu_ls_start};
use nv_rs_abi::NvStatus;

const PAGE: u64 = 0x1000;
pub const SURFACE_BYTES: u32 = 0x20_7a00;
pub const SURFACE_VA: u64 = 0x400_0000;
/// One instance, one root, three directories and two small-page tables.
pub const INSTANCE_BYTES: u64 = 7 * PAGE;

const INIT_WAIT_LINE: u32 = 0x32c;
const INVALID_STATE: NvStatus = NvStatus(0x40);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Framebuffer {
    pub instance: u64,
    pub surface: u64,
    pub end: u64,
}

impl Framebuffer {
    /// Reserve the PMU address-space pages and surface inside the owner's
    /// saved framebuffer range. `start` follows all ACR-owned pages.
    pub fn place(start: u64, limit: u64) -> Result<Self, NvStatus> {
        if start & (PAGE - 1) != 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let surface = start
            .checked_add(INSTANCE_BYTES)
            .ok_or(NvStatus::INSUFFICIENT_RESOURCES)?;
        let bytes = u64::from(SURFACE_BYTES).div_ceil(PAGE) * PAGE;
        let end = surface
            .checked_add(bytes)
            .filter(|end| *end <= limit)
            .ok_or(NvStatus::INSUFFICIENT_RESOURCES)?;
        // The bind subtracts no aperture bits, so the instance page number
        // must fit the 28-bit field that pmu_ls_start::instance_word writes.
        if start >> 40 != 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        Ok(Self {
            instance: start,
            surface,
            end,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Receipt {
    pub arguments: [u8; pmu_ls_start::ARGUMENT_BYTES],
    pub falcon_value: u16,
    pub build: [[u8; pmu_fbq::BUILD_FIELD_BYTES]; 2],
    /// W108: protected-port heap seed observations (boundary, PORT_ERROR bits, read-back).
    pub heap_seed_obs: [u32; 3],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Init(NvStatus),
    /// The owner must keep framebuffer/DMA storage reserved until the
    /// Falcon is confirmed stopped.
    Stop {
        status: NvStatus,
        init_error: Option<NvStatus>,
    },
}

fn valid_inputs(inputs: &pmu_ls_start::Inputs) -> bool {
    inputs.surface_bytes == SURFACE_BYTES && inputs.instance_address & (PAGE - 1) == 0
}

/// Start a signed GP107 PMU on the caller's framebuffer and take a real INIT
/// message. The caller owns the transport and must quiesce the Falcon before
/// releasing the framebuffer or DMA mapping, including on partial failure.
pub fn start<S: pmu_ls_start::Io + pmu_fbq::Io>(
    io: &mut S,
    inputs: &pmu_ls_start::Inputs,
    transport: &mut pmu_fbq::Transport,
    mut poll_delay: impl FnMut(),
) -> Result<Receipt, NvStatus> {
    if !valid_inputs(inputs) {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    if transport.is_ready() || transport.has_failed() {
        return Err(INVALID_STATE);
    }
    let load = pmu_ls_start::load(io, inputs)?;
    // W108: heap-seed observations (boundary, PORT_ERROR bits, read-back; zeros when off).
    io.note(0x4c47_0584, load.heap_seed_obs[0]);
    io.note(0x4c47_0585, load.heap_seed_obs[1]);
    io.note(0x4c47_0586, load.heap_seed_obs[2]);
    if load.status != NvStatus::OK {
        return Err(load.status);
    }
    if load.state != pmu_irq_service::STATE_STARTED {
        return Err(INVALID_STATE);
    }
    wait_init(io, transport, &mut poll_delay)?;
    transport.interrupt_entry = Some(pmu_irq_service::Gate::running(
        pmu_irq_service::STATE_INIT_DONE,
    ));
    Ok(Receipt {
        arguments: load.arguments,
        falcon_value: transport.falcon_value(),
        build: transport.build,
        heap_seed_obs: load.heap_seed_obs,
    })
}

/// Exercise the normal direct Load path and require a valid INIT received
/// through the PMU interrupt service. The consumer supplies the read-only
/// clock/fuse providers and memory operations through the existing traits.
/// The stop callback must quiesce PMU DMA even on partial startup failures.
pub fn verify<S: pmu_ls_start::Io + pmu_fbq::Io>(
    io: &mut S,
    inputs: &pmu_ls_start::Inputs,
    poll_delay: impl FnMut(),
    after_init: impl FnOnce(&mut S, &mut pmu_fbq::Transport) -> Result<(), NvStatus>,
    stop: impl FnOnce(&mut S, &mut pmu_fbq::Transport) -> Result<(), NvStatus>,
) -> Result<Receipt, Error> {
    if !valid_inputs(inputs) {
        return Err(Error::Init(NvStatus::INVALID_ARGUMENT));
    }

    let mut transport = pmu_fbq::Transport::for_gp107();
    let result = (|| {
        let receipt = start(io, inputs, &mut transport, poll_delay)?;
        after_init(io, &mut transport)?;
        Ok(receipt)
    })();
    let stopped = stop(io, &mut transport);
    transport.shut_down();
    stopped.map_err(|status| Error::Stop {
        status,
        init_error: result.as_ref().err().copied(),
    })?;
    result.map_err(Error::Init)
}

fn wait_init<S: pmu_fbq::Io>(
    io: &mut S,
    transport: &mut pmu_fbq::Transport,
    poll_delay: &mut impl FnMut(),
) -> Result<(), NvStatus> {
    let gate = pmu_irq_service::Gate::running(pmu_irq_service::STATE_STARTED);
    let mut scratch = [0; 0x18];
    let mut timeout = io.timeout_start()?;
    loop {
        if io.interrupt_pass()? {
            let pass = pmu_irq_service::service(io, transport, &gate, &mut scratch)?;
            if let Some(status) = pass.init {
                return match (status, transport.is_ready()) {
                    (NvStatus::OK, true) => Ok(()),
                    (NvStatus::OK, false) => Err(INVALID_STATE),
                    _ => Err(status),
                };
            }
        }
        let status = io.timeout_check(&mut timeout, INIT_WAIT_LINE)?;
        if status != NvStatus::OK {
            return Err(status);
        }
        poll_delay();
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::pmu_irq_service::tests::Model;
    use std::vec;

    #[test]
    fn lays_out_both_small_page_tables_and_surface() {
        let base = 0x1_1234_5000;
        let memory = Framebuffer::place(base, base + 0x20f000).unwrap();
        assert_eq!(
            memory,
            Framebuffer {
                instance: base,
                surface: base + 0x7000,
                end: base + 0x20f000,
            }
        );
        assert_eq!(
            Framebuffer::place(base, memory.end - 1),
            Err(NvStatus::INSUFFICIENT_RESOURCES)
        );
        assert_eq!(
            Framebuffer::place(base + 1, memory.end),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            Framebuffer::place(1 << 40, (1 << 40) + 0x20f000),
            Err(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn succeeds_only_after_the_firmware_init_interrupt() {
        let mut model = Model::new(0, 1);
        let mut init = vec![0; 0x40];
        init[0] = 0x0f;
        init[1] = 0x3c;
        init[0x20..0x26].copy_from_slice(&[0x00, 0x01, 0x00, 0x02, 0x34, 0x12]);
        model
            .deliveries
            .push((1, 1, vec![(pmu_fbq::MSGQ_OFFSET as usize, init)]));
        model.checks.push(pmu_fbq::TIMEOUT.0);
        let mut transport = pmu_fbq::Transport::for_gp107();
        assert!(!transport.is_ready());

        assert_eq!(wait_init(&mut model, &mut transport, &mut || {}), Ok(()));
        assert!(transport.is_ready());
        assert_eq!(transport.falcon_value(), 0x1234);
        assert_eq!(model.register(pmu_fbq::MSGQ_TAIL), 1);
    }

    #[test]
    fn a_pending_bit_without_init_is_a_failure() {
        let mut model = Model::new(0, 1);
        model.deliveries.push((1, 1, vec![]));
        model.checks.push(pmu_fbq::TIMEOUT.0);
        let mut transport = pmu_fbq::Transport::for_gp107();
        assert_eq!(
            wait_init(&mut model, &mut transport, &mut || {}),
            Err(INVALID_STATE)
        );
        assert!(!transport.is_ready());
    }

    #[test]
    fn an_empty_queue_times_out() {
        let mut model = Model::new(0, 0);
        model.reads.insert(pmu_irq_service::IRQSTAT, vec![0]);
        model.checks.push(pmu_fbq::TIMEOUT.0);
        let mut transport = pmu_fbq::Transport::for_gp107();
        assert_eq!(
            wait_init(&mut model, &mut transport, &mut || {}),
            Err(pmu_fbq::TIMEOUT)
        );
        assert!(!transport.is_ready());
        assert_eq!(model.register(pmu_fbq::MSGQ_TAIL), 0);
    }
}
