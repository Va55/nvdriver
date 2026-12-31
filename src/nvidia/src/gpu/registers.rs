//! PCI configuration windows recovered from original _nv031092/_nv031264 and
//! _nv031102/_nv031266. This layout must be selected by the chip HAL; it is not
//! a generic mapping for Hopper, integrated GPUs, or every supported device.
use nv_rs_abi::NvStatus;
pub const PCFG_BASE: u32 = 0x88000;
pub const FUNCTION1_BASE: u32 = 0x8a000;
pub const LAST_DWORD: u32 = 0xffc;
const GENERIC: NvStatus = NvStatus(0xffff);
/// The owning caller must apply the original register-access state and route
/// virtualization/intercepted accesses separately before this physical branch. Input
/// offsets here are aligned to a dword after the original bounds predicate.
/// This module supplies no raw-MMIO implementation and acquires no PCI device.
pub trait RegisterIo {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus>;
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus>;
    /// Masks an asserted replayable fault notification owned by this IRQ and schedules its service.
    /// With no sampled status, the IRQ backend checks for a notification that arrived during the pass.
    fn defer_replayable_fault_irq(&mut self, _hub_status: Option<u32>) -> Result<bool, NvStatus> {
        Ok(false)
    }
    /// Makes a command-queue update visible to the device before the producer
    /// head register is rung. Hosts backed by non-coherent DMA must override
    /// this; register-only mocks use the no-op default.
    fn publish_cmdq(&mut self, _ring: &[u8]) -> Result<(), NvStatus> {
        Ok(())
    }
    /// Refreshes a message-queue ring from device-written DMA before it is
    /// decoded. Hosts backed by non-coherent DMA must override this;
    /// register-only mocks use the no-op default.
    fn refresh_msgq(&mut self, _ring: &mut [u8]) -> Result<(), NvStatus> {
        Ok(())
    }
    /// [`super::sm_errors::SmErrors::stamp`] for the SM errors of the context that is read next.
    fn sm_error_stamp(&mut self) -> u64 {
        0
    }
    /// Keeps the error of a shader processor (SM) for the context with this instance block. Called
    /// before the registers are cleared; must not wait.
    fn sm_error(&mut self, _instance: u64, _error: &super::sm_errors::SmError) {}
}
/// Selects only the verified BAR0 PCI-config-window HAL variant.
pub struct ConfigWindow<B: RegisterIo> {
    backend: B,
    suppress_function1: bool,
}
impl<B: RegisterIo> ConfigWindow<B> {
    pub fn new(backend: B, suppress_function1: bool) -> Self {
        Self {
            backend,
            suppress_function1,
        }
    }
    pub fn bus_read(&mut self, index: u32) -> Result<u32, NvStatus> {
        if index > LAST_DWORD {
            return Err(GENERIC);
        }
        self.backend.read32((PCFG_BASE + index) & !3)
    }
    pub fn bus_write(&mut self, index: u32, value: u32) -> Result<(), NvStatus> {
        if index > LAST_DWORD {
            return Err(GENERIC);
        }
        self.backend.write32((PCFG_BASE + index) & !3, value)
    }
    pub fn function_read(&mut self, function: u32, index: u32) -> Result<u32, NvStatus> {
        if index > LAST_DWORD {
            return Err(GENERIC);
        }
        match function {
            0 => self.bus_read(index),
            1 if self.suppress_function1 => Ok(0),
            1 => self.backend.read32((FUNCTION1_BASE + index) & !3),
            _ => Err(GENERIC),
        }
    }
    pub fn function_write(
        &mut self,
        function: u32,
        index: u32,
        value: u32,
    ) -> Result<(), NvStatus> {
        if index > LAST_DWORD {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        match function {
            0 => self.bus_write(index, value),
            1 if self.suppress_function1 => Ok(()),
            1 => self.backend.write32((FUNCTION1_BASE + index) & !3, value),
            _ => Err(NvStatus::INVALID_ARGUMENT),
        }
    }
    pub fn backend(&self) -> &B {
        &self.backend
    }
}
#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;
    #[derive(Default)]
    struct Io {
        calls: Vec<(u32, Option<u32>)>,
        fail: bool,
    }
    impl RegisterIo for Io {
        fn read32(&mut self, o: u32) -> Result<u32, NvStatus> {
            self.calls.push((o, None));
            if self.fail {
                Err(NvStatus(0x51))
            } else {
                Ok(o)
            }
        }
        fn write32(&mut self, o: u32, v: u32) -> Result<(), NvStatus> {
            self.calls.push((o, Some(v)));
            if self.fail {
                Err(NvStatus(0x51))
            } else {
                Ok(())
            }
        }
    }
    #[test]
    fn exact_mapping_and_dword_rounding() {
        let mut w = ConfigWindow::new(Io::default(), false);
        assert_eq!(w.bus_read(7), Ok(PCFG_BASE + 4));
        w.bus_write(LAST_DWORD, 42).unwrap();
        assert_eq!(w.function_read(1, 3), Ok(FUNCTION1_BASE));
        w.function_write(1, 0xffb, 7).unwrap();
        assert_eq!(
            w.backend().calls.as_slice(),
            &[
                (PCFG_BASE + 4, None),
                (PCFG_BASE + LAST_DWORD, Some(42)),
                (FUNCTION1_BASE, None),
                (FUNCTION1_BASE + 0xff8, Some(7))
            ]
        );
    }
    #[test]
    fn invalid_offsets_no_io_statuses_differ() {
        let mut w = ConfigWindow::new(Io::default(), false);
        for index in [0xffd, u32::MAX] {
            assert_eq!(w.bus_read(index), Err(GENERIC));
            assert_eq!(w.bus_write(index, 0), Err(GENERIC));
            assert_eq!(
                w.function_write(0, index, 0),
                Err(NvStatus::INVALID_ARGUMENT)
            );
        }
        assert_eq!(w.function_read(2, 0), Err(GENERIC));
        assert_eq!(w.function_write(2, 0, 0), Err(NvStatus::INVALID_ARGUMENT));
        assert!(w.backend().calls.is_empty());
    }
    #[test]
    fn suppressed_function_and_backend_errors() {
        let mut w = ConfigWindow::new(Io::default(), true);
        assert_eq!(w.function_read(1, 0), Ok(0));
        assert_eq!(w.function_write(1, 0, 42), Ok(()));
        assert!(w.backend().calls.is_empty());
        let mut w = ConfigWindow::new(
            Io {
                fail: true,
                ..Default::default()
            },
            false,
        );
        assert_eq!(w.bus_read(0), Err(NvStatus(0x51)));
        assert_eq!(w.bus_write(0, 0), Err(NvStatus(0x51)));
    }
}
