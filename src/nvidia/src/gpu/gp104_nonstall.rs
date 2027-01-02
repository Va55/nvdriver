//! Linux GP104 PF notification services selected by `Intr.PreInitLocked` on the Tesla P4.
use crate::gpu::{
    bar0_poll::read32_checked,
    gv100::stall_routes::{Engine, Route, StallRoutes},
    registers::RegisterIo,
    video_falcon::{FALCON_IRQSCLR, FALCON_IRQSTAT, FALCON_IRQ_SWGEN1},
};
use crate::mmu::engine_cache::Published;
use nv_rs_abi::NvStatus;

const PMC_INTR_NONSTALL: u32 = 0x104;
const PFIFO_INTR_0: u32 = 0x2100;
const PFIFO_RUNLIST_EVENT_BIT: u32 = 1 << 31;
const PGRAPH_NONSTALL_INTR: u32 = 0x40_0120;
const CE_INTR_STATUS_BASE: u32 = 0x10_4410;
const CE_INTR_STRIDE: u32 = 0x80;
const NONSTALL_BIT: u32 = 2;
const NVENC0_BASE: u32 = 0x1c_8000;
const NVENC1_BASE: u32 = 0x1c_c000;
const SEC2_BASE: u32 = 0x8_7000;
const NVDEC0_BASE: u32 = 0x8_4000;
const MAX_GP104_SOURCES: usize = 9;

/// The staged P4 can expose one GR, four CEs, two encoders, one decoder and SEC2.
/// The vector and service order belong to the PFIFO table of this device.
#[derive(Clone, Copy)]
pub struct Sources {
    entries: [(Engine, u8); MAX_GP104_SOURCES],
    count: u8,
}

impl Sources {
    /// Precondition: `Ok(Some(descriptor))` assumes every included P4 hardware row already has a
    /// registered, identity-mapped `IntrService` notification provider; PFIFO validity and an
    /// allowed engine ID do not establish registration, so live callers must gate rows at init.
    pub fn from_fifo(cache: &Published<'_>) -> Result<Self, NvStatus> {
        let mut entries = [Route::EMPTY; MAX_GP104_SOURCES];
        let count = cache.hardware_count();
        StallRoutes::from_fifo(cache, &mut entries, |descriptor| Ok(Some(descriptor)))?;
        let mut sources = Self {
            entries: [(Route::EMPTY.engine, 0); MAX_GP104_SOURCES],
            count: count as u8,
        };
        for (dst, route) in sources.entries[..count].iter_mut().zip(&entries[..count]) {
            let engine = route.engine.index();
            if !matches!(engine, 15..=18 | 38 | 39 | 47 | 65 | 84) {
                return Err(NvStatus::NOT_SUPPORTED);
            }
            *dst = (route.engine, route.pmc.trailing_zeros() as u8);
        }
        Ok(sources)
    }

    pub fn with_routes<R>(&self, visit: impl FnOnce(&StallRoutes<'_>) -> R) -> R {
        let mut routes = [Route::EMPTY; MAX_GP104_SOURCES];
        let count = usize::from(self.count).min(MAX_GP104_SOURCES);
        for (dst, &(index, bit)) in routes[..count].iter_mut().zip(&self.entries[..count]) {
            *dst = Route::device(
                index,
                if bit == 32 { u32::MAX } else { u32::from(bit) },
                false,
            );
        }
        visit(&StallRoutes::gp104(&routes[..count]))
    }
}

/// GP104 notification indices from `cl2080_notification.h` and their deferred event bits.
pub fn event_slot(index: u32) -> Option<u32> {
    match index {
        0x0c => Some(0),                       // GR0
        0x17..=0x1a => Some(1 + index - 0x17), // CE0..3
        35 => Some(11),                        // FIFO method
        38 => Some(12),                        // NVENC0
        39 => Some(13),                        // NVENC1
        115 => Some(14),                       // SEC2
        14 => Some(15),                        // NVDEC0
        _ => None,
    }
}

/// `_nv037736rm` through each P4 `IntrService+0x30`. The engine notification follows
/// the leaf callback even when another consumer has already cleared the status.
/// Fails closed with `INVALID_STATE` on PRI-fault or bus-loss BAR0 readbacks without
/// issuing ack writes or setting notification bits.
pub fn dispatch(
    io: &mut impl RegisterIo,
    engine: Engine,
    events: &mut u32,
) -> Result<(), NvStatus> {
    let index = engine.index();
    let slot = match index {
        4 => {
            // `_nv028247rm`: GP104 has no per-runlist notification (`+0x93b == 0`).
            if read32_checked(io, PFIFO_INTR_0)? & PFIFO_RUNLIST_EVENT_BIT == 0 {
                return Ok(());
            }
            io.write32(PFIFO_INTR_0, PFIFO_RUNLIST_EVENT_BIT)?;
            11
        }
        46 => return Ok(()), // `_nv040918rm`
        84 => {
            if read32_checked(io, PGRAPH_NONSTALL_INTR)? & NONSTALL_BIT != 0 {
                io.write32(PGRAPH_NONSTALL_INTR, NONSTALL_BIT)?;
            }
            0
        }
        15..=18 => {
            let instance = u32::from(index - 15);
            let status_reg = CE_INTR_STATUS_BASE + CE_INTR_STRIDE * instance;
            let status = read32_checked(io, status_reg)?;
            let enable = read32_checked(io, status_reg - 4)?;
            if status & enable & NONSTALL_BIT != 0 {
                io.write32(status_reg, NONSTALL_BIT)?;
            } else {
                read32_checked(io, PMC_INTR_NONSTALL)?; // original's diagnostic includes PMC1
            }
            1 + instance
        }
        38 | 39 | 47 | 65 => {
            let (base, slot) = match index {
                38 => (NVENC0_BASE, 12),
                39 => (NVENC1_BASE, 13),
                47 => (SEC2_BASE, 14),
                _ => (NVDEC0_BASE, 15),
            };
            if read32_checked(io, base + FALCON_IRQSTAT)? & FALCON_IRQ_SWGEN1 != 0 {
                io.write32(base + FALCON_IRQSCLR, FALCON_IRQ_SWGEN1)?;
            }
            slot
        }
        // IntrService table entry is null for the other fixed GP104 rows (`_nv037736rm+0xd0`).
        _ => return Err(NvStatus(0xffff)),
    };
    *events |= 1 << slot;
    Ok(())
}

const ARMED_PF: crate::gpu::gv100::nonstall::DeviceState =
    crate::gpu::gv100::nonstall::DeviceState {
        reporting_enabled: true,
        connected: true,
        lost: false,
        access_blocked: false,
        rail_gated: false,
    };

/// The owner holds the PF in D0, with accessible registers and hardware reporting enabled.
pub fn pending(io: &mut impl RegisterIo, sources: &Sources) -> Result<bool, NvStatus> {
    sources.with_routes(|routes| {
        crate::gpu::gv100::nonstall::pending(io, &ARMED_PF, Some(routes))
            .map(|engines| !engines.is_empty())
    })
}

/// Take a fresh PMC1 sample as `Intr+0x120` does, either in the ISR or in its locked bottom half.
/// Returns the aggregated dispatch status (`NvStatus::OK` or `0xffff` when any leaf failed)
/// while preserving succeeded events from unaffected routes.
pub fn service(
    io: &mut impl RegisterIo,
    sources: &Sources,
    events: &mut u32,
) -> Result<NvStatus, NvStatus> {
    sources.with_routes(|routes| {
        crate::gpu::gv100::nonstall::service(io, &ARMED_PF, Some(routes), |io, engine| {
            dispatch(io, engine, events).err().unwrap_or(NvStatus::OK)
        })
        .map(|result| result.status)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockIo {
        pmc1: u32,
        fifo: u32,
        ce_enable: u32,
        fail_ce: bool,
        saw_pmc1: bool,
        last_write: Option<(u32, u32)>,
    }

    impl Default for MockIo {
        fn default() -> Self {
            Self {
                pmc1: (1 << 12) | (1 << 16),
                fifo: 0,
                ce_enable: NONSTALL_BIT,
                fail_ce: false,
                saw_pmc1: false,
                last_write: None,
            }
        }
    }

    impl RegisterIo for MockIo {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                PMC_INTR_NONSTALL => {
                    self.saw_pmc1 = true;
                    Ok(self.pmc1)
                }
                PFIFO_INTR_0 => Ok(self.fifo),
                PGRAPH_NONSTALL_INTR => Ok(NONSTALL_BIT),
                0x10_4410 | 0x10_4490 | 0x10_4510 | 0x10_4590 if self.fail_ce => {
                    Err(NvStatus(0xffff))
                }
                0x10_4410 | 0x10_4490 | 0x10_4510 | 0x10_4590 => Ok(NONSTALL_BIT),
                0x10_440c | 0x10_448c | 0x10_450c | 0x10_458c => Ok(self.ce_enable),
                0x1c_8008 | 0x1c_c008 | 0x8_7008 | 0x8_4008 => Ok(FALCON_IRQ_SWGEN1),
                _ => Ok(0),
            }
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.last_write = Some((offset, value));
            Ok(())
        }
    }

    #[test]
    fn event_slot_maps_gp104_notifications_and_rejects_unknown() {
        assert_eq!(event_slot(0x0c), Some(0));
        assert_eq!(event_slot(0x17), Some(1));
        assert_eq!(event_slot(0x1a), Some(4));
        assert_eq!(event_slot(35), Some(11));
        assert_eq!(event_slot(38), Some(12));
        assert_eq!(event_slot(39), Some(13));
        assert_eq!(event_slot(115), Some(14));
        assert_eq!(event_slot(14), Some(15));
        assert_eq!(event_slot(0), None);
        assert_eq!(event_slot(0x1b), None);
    }

    #[test]
    fn dispatch_handles_fifo_sw_ce_falcons_and_null_service_rows() {
        let (mut io, mut ev, eng) = (MockIo::default(), 0u32, |id| Engine::new(id).unwrap());

        assert_eq!(dispatch(&mut io, eng(4), &mut ev), Ok(()));
        assert_eq!((ev, io.last_write), (0, None));
        io.fifo = PFIFO_RUNLIST_EVENT_BIT;
        assert_eq!(dispatch(&mut io, eng(4), &mut ev), Ok(()));
        assert_eq!(
            (ev, io.last_write),
            (1 << 11, Some((PFIFO_INTR_0, PFIFO_RUNLIST_EVENT_BIT)))
        );

        assert_eq!(dispatch(&mut io, eng(46), &mut ev), Ok(()));
        assert_eq!(dispatch(&mut io, eng(1), &mut ev), Err(NvStatus(0xffff)));

        (io.ce_enable, io.saw_pmc1, io.last_write) = (0, false, None);
        assert_eq!(dispatch(&mut io, eng(18), &mut ev), Ok(()));
        assert!(io.saw_pmc1 && io.last_write.is_none() && (ev & (1 << 4)) != 0);

        for (id, base, slot) in [
            (38, NVENC0_BASE, 12),
            (39, NVENC1_BASE, 13),
            (47, SEC2_BASE, 14),
            (65, NVDEC0_BASE, 15),
        ] {
            io.last_write = None;
            assert_eq!(dispatch(&mut io, eng(id), &mut ev), Ok(()));
            assert_eq!(
                io.last_write,
                Some((base + FALCON_IRQSCLR, FALCON_IRQ_SWGEN1))
            );
            assert_ne!(ev & (1 << slot), 0);
        }
    }

    #[test]
    fn pending_and_service_report_leaf_failure_while_preserving_other_events() {
        let mut sources = Sources {
            entries: [(Engine::new(84).unwrap(), 12); MAX_GP104_SOURCES],
            count: 2,
        };
        sources.entries[1] = (Engine::new(15).unwrap(), 16);

        let (mut ok_io, mut ev) = (MockIo::default(), 0u32);
        assert_eq!(pending(&mut ok_io, &sources), Ok(true));
        assert_eq!(service(&mut ok_io, &sources, &mut ev), Ok(NvStatus::OK));
        assert_eq!(ev, (1 << 0) | (1 << 1));

        let (mut partial_io, mut ev) = (
            MockIo {
                fail_ce: true,
                ..Default::default()
            },
            0u32,
        );
        assert_eq!(
            service(&mut partial_io, &sources, &mut ev),
            Ok(NvStatus(0xffff))
        );
        assert_eq!(ev, 1 << 0);
    }

    #[test]
    fn dispatch_fails_closed_on_pri_faults_and_bus_loss_without_acking() {
        struct FaultIo {
            fault_reg: u32,
            fault_val: u32,
            ce_enable: u32,
            last_write: Option<(u32, u32)>,
        }
        impl RegisterIo for FaultIo {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                if offset == self.fault_reg {
                    return Ok(self.fault_val);
                }
                Ok(match offset {
                    PMC_INTR_NONSTALL => (1 << 12) | (1 << 16),
                    PFIFO_INTR_0 => PFIFO_RUNLIST_EVENT_BIT,
                    PGRAPH_NONSTALL_INTR => NONSTALL_BIT,
                    0x10_4410 => NONSTALL_BIT,
                    0x10_440c => self.ce_enable,
                    0x1c_8008 | 0x1c_c008 | 0x8_7008 | 0x8_4008 => FALCON_IRQ_SWGEN1,
                    _ => 0,
                })
            }
            fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
                self.last_write = Some((offset, value));
                Ok(())
            }
        }

        let cases = [
            (4, PFIFO_INTR_0, NONSTALL_BIT),
            (84, PGRAPH_NONSTALL_INTR, NONSTALL_BIT),
            (15, CE_INTR_STATUS_BASE, NONSTALL_BIT),
            (15, CE_INTR_STATUS_BASE - 4, NONSTALL_BIT),
            (15, PMC_INTR_NONSTALL, 0),
            (38, NVENC0_BASE + FALCON_IRQSTAT, NONSTALL_BIT),
            (39, NVENC1_BASE + FALCON_IRQSTAT, NONSTALL_BIT),
            (47, SEC2_BASE + FALCON_IRQSTAT, NONSTALL_BIT),
            (65, NVDEC0_BASE + FALCON_IRQSTAT, NONSTALL_BIT),
        ];
        for (engine_id, fault_reg, ce_enable) in cases {
            for fault_val in [0xbadf_5000, u32::MAX] {
                let mut io = FaultIo {
                    fault_reg,
                    fault_val,
                    ce_enable,
                    last_write: None,
                };
                let mut ev = 0u32;
                assert_eq!(
                    dispatch(&mut io, Engine::new(engine_id).unwrap(), &mut ev),
                    Err(crate::rmapi::status::INVALID_STATE),
                    "engine={engine_id} reg={fault_reg:#x} val={fault_val:#x}"
                );
                assert_eq!(io.last_write, None);
                assert_eq!(ev, 0);
            }
        }
    }
}
