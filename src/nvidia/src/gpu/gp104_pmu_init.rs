//! Bounded first INIT verification for the authenticated GP104 PMU.
//!
//! The transaction owns the firmware, framebuffer bytes, register lock and DMA
//! mappings. It stages an instance block and a zeroed framebuffer surface before
//! calling the Load routine in NVIDIA's driver (`_nv051860rm`). A successful
//! probe still stops the Falcon before the caller starts ACR unload or restores
//! any VRAM.

use super::{
    pmu_fbq,
    pmu_irq_service::{self, INVALID_STATE},
    pmu_ls_start, pmu_surface_size,
};
use nv_rs_abi::NvStatus;

const PAGE: u64 = pmu_surface_size::INSTANCE_BLOCK_BYTES;
/// 40-bit physical address ceiling (28-bit 4 KiB page number in `instance_word`).
const ADDRESS_LIMIT: u64 = 1 << 40;
/// Super-surface size returned by `_nv052179rm` -> `_nv052177rm` for GP104
/// (chip HAL `0x1f`, identical to `GV100_SUPER_SURFACE_BYTES`).
pub const SURFACE_BYTES: u32 = pmu_surface_size::GV100_SUPER_SURFACE_BYTES as u32;
pub const SURFACE_VA: u64 = 0x400_0000;
/// One instance, one root, three directories and two small-page tables.
pub const INSTANCE_BYTES: u64 = 7 * PAGE;

const INIT_WAIT_LINE: u32 = 0x32c;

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
        // The bind subtracts no aperture bits, so the instance page number
        // must be 4 KiB-aligned and fit the 28-bit field written by
        // `pmu_ls_start::instance_word`.
        if start & (PAGE - 1) != 0 || start >= ADDRESS_LIMIT {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let surface = start
            .checked_add(INSTANCE_BYTES)
            .ok_or(NvStatus::INSUFFICIENT_RESOURCES)?;
        let bytes = u64::from(SURFACE_BYTES).next_multiple_of(PAGE);
        let end = surface
            .checked_add(bytes)
            .filter(|end| *end <= limit && *end <= ADDRESS_LIMIT)
            .ok_or(NvStatus::INSUFFICIENT_RESOURCES)?;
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
}

pub fn valid_inputs(inputs: &pmu_ls_start::Inputs) -> bool {
    if inputs.surface_bytes != SURFACE_BYTES
        || inputs.instance_address & (PAGE - 1) != 0
        || inputs.surface_address & (PAGE - 1) != 0
    {
        return false;
    }
    let surface_bytes = u64::from(SURFACE_BYTES).next_multiple_of(PAGE);
    let Some(instance_end) = inputs
        .instance_address
        .checked_add(PAGE)
        .filter(|end| *end <= ADDRESS_LIMIT)
    else {
        return false;
    };
    let Some(surface_end) = inputs
        .surface_address
        .checked_add(surface_bytes)
        .filter(|end| *end <= ADDRESS_LIMIT)
    else {
        return false;
    };
    instance_end <= inputs.surface_address || surface_end <= inputs.instance_address
}

fn prepare_transport(transport: &mut pmu_fbq::Transport) -> Result<(), NvStatus> {
    if transport.is_ready() || transport.has_failed() {
        return Err(INVALID_STATE);
    }
    transport.set_pascal_command_heads();
    Ok(())
}

/// Start a signed GP104 PMU on the caller's framebuffer and take a real INIT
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
    prepare_transport(transport)?;
    let load = pmu_ls_start::load(io, inputs)?;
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
    })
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
            // `pmu_irq_service::service` currently maps a firmware-rejected INIT
            // to `Err(INVALID_STATE)` after marking `transport.has_failed()`.
            let pass = pmu_irq_service::service(io, transport, &gate, &mut scratch)?;
            if let Some(status) = pass.init {
                return match (status, transport.is_ready()) {
                    (NvStatus::OK, true) => Ok(()),
                    (NvStatus::OK, false) => Err(INVALID_STATE),
                    _ => Err(status),
                };
            }
        }
        poll_delay();
        let status = io.timeout_check(&mut timeout, INIT_WAIT_LINE)?;
        if status != NvStatus::OK {
            return Err(status);
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::pmu_irq_service::tests::Model;
    use std::vec;

    fn queue_init(model: &mut Model, status: u8) {
        let mut init = vec![0; 0x40];
        init[0] = 0x0f;
        init[1] = 0x3c;
        init[0x20..0x26].copy_from_slice(&[0x00, 0x01, 0x00, 0x02, 0x34, 0x12]);
        init[0x26] = status;
        model
            .deliveries
            .push((1, 1, vec![(pmu_fbq::MSGQ_OFFSET as usize, init)]));
    }

    fn deliver_init(model: &mut Model, transport: &mut pmu_fbq::Transport) {
        queue_init(model, 0);
        model.checks.push(pmu_fbq::TIMEOUT.0);
        assert_eq!(wait_init(model, transport, &mut || {}), Ok(()));
    }

    #[test]
    fn lays_out_both_small_page_tables_and_surface() {
        assert_eq!(
            pmu_surface_size::super_surface(0x1f, || false).bytes,
            u64::from(SURFACE_BYTES)
        );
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
        let max_start = ADDRESS_LIMIT - 0x20f000;
        assert_eq!(
            Framebuffer::place(max_start, ADDRESS_LIMIT).unwrap().end,
            ADDRESS_LIMIT
        );
        assert_eq!(
            Framebuffer::place(max_start + PAGE, ADDRESS_LIMIT + PAGE),
            Err(NvStatus::INSUFFICIENT_RESOURCES)
        );
        assert_eq!(
            Framebuffer::place(0xff_ffff_f000, 0x100_0020_e000),
            Err(NvStatus::INSUFFICIENT_RESOURCES)
        );
    }

    #[test]
    fn prepares_pascal_command_heads_for_default_and_pascal_transports() {
        for mut transport in [
            pmu_fbq::Transport::default(),
            pmu_fbq::Transport::for_pascal(),
        ] {
            assert_eq!(prepare_transport(&mut transport), Ok(()));
            assert_eq!(
                transport.command_head(pmu_fbq::Queue::High),
                pmu_fbq::GP10X_HPQ_HEAD
            );
            assert_eq!(
                transport.command_head(pmu_fbq::Queue::Low),
                pmu_fbq::GP10X_LPQ_HEAD
            );
        }
    }

    #[test]
    fn init_rejects_instance_address_truncation_and_bad_inputs() {
        let surface_aligned = u64::from(SURFACE_BYTES).next_multiple_of(PAGE);
        let mut inputs = pmu_ls_start::Inputs::traced_v100();
        assert!(valid_inputs(&inputs));
        inputs.instance_address = ADDRESS_LIMIT - PAGE;
        assert!(valid_inputs(&inputs));
        inputs.instance_address = ADDRESS_LIMIT;
        assert!(!valid_inputs(&inputs));
        inputs.instance_address = PAGE + 4;
        assert!(!valid_inputs(&inputs));
        inputs.instance_address = PAGE;
        inputs.surface_bytes = SURFACE_BYTES - 1;
        assert!(!valid_inputs(&inputs));

        // Surface alignment, 40-bit end bound, and non-overlap with the instance block.
        let mut s = pmu_ls_start::Inputs::traced_v100();
        s.surface_address = ADDRESS_LIMIT - surface_aligned;
        assert!(valid_inputs(&s));
        s.surface_address = ADDRESS_LIMIT - surface_aligned + PAGE;
        assert!(!valid_inputs(&s));
        s.surface_address = u64::MAX - PAGE + 1;
        assert!(!valid_inputs(&s));
        s.surface_address = PAGE + 0x80;
        assert!(!valid_inputs(&s));

        // Exact adjacency is valid; any overlap between instance and super-surface is rejected.
        let mut adj = pmu_ls_start::Inputs::traced_v100();
        adj.instance_address = 0x10_0000;
        adj.surface_address = adj.instance_address + PAGE;
        assert!(valid_inputs(&adj));
        adj.surface_address = adj.instance_address;
        assert!(!valid_inputs(&adj));
        adj.instance_address = 0x40_0000;
        adj.surface_address = adj.instance_address - surface_aligned;
        assert!(valid_inputs(&adj));
        adj.surface_address = adj.instance_address - surface_aligned + PAGE;
        assert!(!valid_inputs(&adj));
    }

    #[test]
    fn succeeds_only_after_the_firmware_init_interrupt() {
        let mut model = Model::new(0, 1);
        let mut transport = pmu_fbq::Transport::for_pascal();
        assert!(!transport.is_ready());

        deliver_init(&mut model, &mut transport);
        assert!(transport.is_ready());
        assert_eq!(transport.falcon_value(), 0x1234);
        assert_eq!(model.register(pmu_fbq::MSGQ_TAIL), 1);
    }

    #[test]
    fn a_pending_bit_without_init_is_a_failure() {
        let mut model = Model::new(0, 1);
        model.deliveries.push((1, 1, vec![]));
        model.checks.push(pmu_fbq::TIMEOUT.0);
        let mut transport = pmu_fbq::Transport::for_pascal();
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
        let mut transport = pmu_fbq::Transport::for_pascal();
        let mut delays = 0;
        assert_eq!(
            wait_init(&mut model, &mut transport, &mut || delays += 1),
            Err(pmu_fbq::TIMEOUT)
        );
        assert_eq!(delays, 1);
        assert!(!transport.is_ready());
        assert_eq!(model.register(pmu_fbq::MSGQ_TAIL), 0);
    }

    #[test]
    fn firmware_rejected_init_marks_transport_failed() {
        let mut model = Model::new(0, 1);
        queue_init(&mut model, 1);
        let mut transport = pmu_fbq::Transport::for_pascal();
        assert_eq!(
            wait_init(&mut model, &mut transport, &mut || {}),
            Err(INVALID_STATE)
        );
        assert!(transport.has_failed());
        assert!(!transport.is_ready());
        assert_eq!(prepare_transport(&mut transport), Err(INVALID_STATE));
    }
}
