//! Selected GV100005876+248=028470 first ACR HS virtual-DMA launch parent.
//! Real clock/reset, framebuffer image, Falcon VM/instance, DMEM/start/wait
//! providers are mandatory. No synthetic owner, WPR authorization or ready
//! token is created. Missing leaves quarantine the retained partial owner.
use super::{
    acr_image::ServiceError, bar0_poll::read32_checked, falcon_imem, registers::RegisterIo,
};
use nv_rs_abi::NvStatus;
pub type ServiceResult<T, E> = Result<T, ServiceError<E>>;
/// Canonical fields of the actual constructed Falcon owner. There is no Default
/// or constructor that manufactures initialized hardware state.
pub struct EngineState {
    pub busy: bool,
    pub privileged: bool,
    pub reset_flag_a: bool,
    pub reset_flag_b: bool,
    pub virtual_dma: bool,
    pub second_mapping: bool,
    pub running: bool,
}
pub struct Ownership<V, M> {
    pub vm: Option<V>,
    pub image: Option<M>,
}
pub trait BootIo: RegisterIo + Sized {
    type Unavailable;
    type Bootloader;
    type Image;
    type Vm;
    type Mapping;
    fn engine(&mut self) -> &mut EngineState;
    /// Actual presence of GPU1ea0; an unavailable provider is not absent hardware.
    fn clock_present(&mut self) -> Result<bool, Self::Unavailable>;
    fn bootloader(&mut self) -> ServiceResult<Self::Bootloader, Self::Unavailable>;
    fn metadata(owner: &Self::Bootloader) -> &[u8];
    fn code(owner: &Self::Bootloader) -> &[u8];
    /// Original clock+198 and028467 respectively; preserve canonical field changes.
    fn gate_clock(&mut self) -> Result<(), Self::Unavailable>;
    fn reset_hold(&mut self, hold: bool) -> Result<(), Self::Unavailable>;
    /// Original028746 begins049598(1), then writes interrupt-clear14=ffffffff.
    fn delay_one_microsecond(&mut self) -> Result<(), Self::Unavailable>;
    /// Selected028420 real class90f1/64MiB VM and618 instance binding.
    fn create_vm(&mut self) -> ServiceResult<Self::Vm, Self::Unavailable>;
    /// Selected028379 framebuffer validation and026096 mapping into that VM.
    fn map_image(
        &mut self,
        vm: &mut Self::Vm,
        image: &Self::Image,
    ) -> ServiceResult<Self::Mapping, Self::Unavailable>;
    fn mapped_address(mapping: &Self::Mapping) -> u64;
    /// Actual028759, including owned instance/PDB, register writes and polls.
    fn bind_instance(&mut self, vm: &mut Self::Vm, dma_index: u32)
        -> Result<(), Self::Unavailable>;
    /// Only used if the real instance binder changes virtual_dma to false.
    fn legacy_dma_setup(&mut self) -> Result<(), Self::Unavailable>;
    /// Selected028457/028456 descriptor write. Original records executed errors
    /// but continues; unavailable execution must remain an outer failure.
    fn copy_dmem(&mut self, descriptor: &[u8; 0x54]) -> ServiceResult<NvStatus, Self::Unavailable>;
    fn start(&mut self) -> Result<(), Self::Unavailable>;
    /// Selected028781/028782 wait+actual teardown. Tokens remain in ownership on
    /// failure and are removed only after actual unmap/release completes. On
    /// success canonical running/virtual_dma and owner tokens must be cleared.
    fn wait_finish(
        &mut self,
        ownership: &mut Ownership<Self::Vm, Self::Mapping>,
    ) -> ServiceResult<NvStatus, Self::Unavailable>;
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    New,
    Launching,
    Complete,
    Failed,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Error<E> {
    Quarantined,
    Service(ServiceError<E>),
    Unavailable(E),
    Register(NvStatus),
    Bootloader(falcon_imem::Error),
    OwnershipIncomplete,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Receipt {
    pub executed_status: NvStatus,
    pub dmem_status: NvStatus,
}
/// Must be retained after errors: a failed original child can leave reset flags,
/// an instance, VM, mapping or in-flight Falcon. No implicit Drop destroys them.
#[must_use = "retain the boot owner until actual recovery/completion drains its hardware mappings"]
pub struct Bootstrap<B: BootIo> {
    io: B,
    bootloader: Option<B::Bootloader>,
    ownership: Ownership<B::Vm, B::Mapping>,
    phase: Phase,
}
impl<B: BootIo> Bootstrap<B> {
    pub fn new(io: B) -> Self {
        Self {
            io,
            bootloader: None,
            ownership: Ownership {
                vm: None,
                image: None,
            },
            phase: Phase::New,
        }
    }
    pub fn phase(&self) -> Phase {
        self.phase
    }
    pub fn ownership(&self) -> &Ownership<B::Vm, B::Mapping> {
        &self.ownership
    }
    /// Runs actual recovery/teardown against retained tokens. This never clears
    /// quarantine or creates a retry/readiness grant; caller still owns the
    /// original reset/timeout and GPU-operation serialization contract.
    pub fn with_recovery<R>(
        &mut self,
        recovery: impl FnOnce(&mut B, &mut Ownership<B::Vm, B::Mapping>) -> R,
    ) -> Option<R> {
        if matches!(self.phase, Phase::Failed | Phase::Complete) {
            Some(recovery(&mut self.io, &mut self.ownership))
        } else {
            None
        }
    }
    pub fn io(&self) -> &B {
        &self.io
    }
    /// Executes only the original first virtual-DMA HS launch: index1,
    /// framebuffer2,cache1,virtual1,wait1 and no second image. Actual WPR/image
    /// preparation and selected clock/Falcon ownership must precede this call.
    pub fn launch(
        &mut self,
        descriptor: &mut [u8; 0x54],
        image: &B::Image,
        max_bootloader_words: u32,
    ) -> Result<Receipt, Error<B::Unavailable>> {
        if self.phase != Phase::New {
            return Err(Error::Quarantined);
        }
        self.phase = Phase::Launching;
        let result = self.inner(descriptor, image, max_bootloader_words);
        self.phase = match &result {
            Ok(r) if r.executed_status == NvStatus::OK => Phase::Complete,
            _ => Phase::Failed,
        };
        result
    }
    fn inner(
        &mut self,
        descriptor: &mut [u8; 0x54],
        image: &B::Image,
        max_words: u32,
    ) -> Result<Receipt, Error<B::Unavailable>> {
        if !self.io.clock_present().map_err(Error::Unavailable)? {
            return Err(Error::Service(ServiceError::Executed(NvStatus(0x56))));
        }
        if self.io.engine().busy {
            return Err(Error::Service(ServiceError::Executed(NvStatus(99))));
        }
        let privileged = self.io.engine().privileged;
        self.bootloader = Some(self.io.bootloader().map_err(Error::Service)?);
        let bootloader = self.bootloader.as_ref().unwrap();
        let metadata = B::metadata(bootloader);
        let code = B::code(bootloader);
        let header = metadata
            .get(..16)
            .ok_or(Error::Bootloader(falcon_imem::Error::Bounds))?;
        let bytes = crate::le::idx::u32(header, 12);
        if bytes & 255 != 0 {
            return Err(Error::Service(ServiceError::Executed(NvStatus(0x40))));
        }
        // Bounded checks precede reset/register mutation. Original's unchecked data
        // cannot justify an unbounded word transfer in the standalone kernel.
        if bytes == 0 || bytes as usize > code.len() {
            return Err(Error::Bootloader(falcon_imem::Error::Bounds));
        }
        if bytes / 4 > max_words {
            return Err(Error::Bootloader(falcon_imem::Error::Budget));
        }
        let flag_a = self.io.engine().reset_flag_a;
        self.io.engine().reset_flag_a = false;
        let flag_b = self.io.engine().reset_flag_b;
        self.io.engine().reset_flag_b = false;
        self.io.engine().privileged = true;
        self.io.gate_clock().map_err(Error::Unavailable)?;
        for hold in [true, false, true] {
            self.io.reset_hold(hold).map_err(Error::Unavailable)?;
        }
        self.io.engine().privileged = privileged;
        self.io
            .delay_one_microsecond()
            .map_err(Error::Unavailable)?;
        self.io.write32(0x14, u32::MAX).map_err(Error::Register)?;
        let saved_dma = read32_checked(&mut self.io, 4).map_err(Error::Register)?;
        self.io.engine().virtual_dma = true;
        self.io.write32(4, 0).map_err(Error::Register)?;
        self.io.engine().second_mapping = false;
        self.ownership.vm = Some(self.io.create_vm().map_err(Error::Service)?);
        self.ownership.image = Some(
            self.io
                .map_image(self.ownership.vm.as_mut().unwrap(), image)
                .map_err(Error::Service)?,
        );
        let address = B::mapped_address(self.ownership.image.as_ref().unwrap());
        crate::le::idx::put_u64(descriptor, 0x24, address);
        let data = crate::le::idx::u64(descriptor, 0x40);
        crate::le::idx::put_u64(descriptor, 0x40, data.wrapping_add(address));
        self.io
            .bind_instance(self.ownership.vm.as_mut().unwrap(), 1)
            .map_err(Error::Unavailable)?;
        if !self.io.engine().virtual_dma {
            self.io.write32(0x10c, 0).map_err(Error::Register)?;
            self.io.legacy_dma_setup().map_err(Error::Unavailable)?;
        }
        let dmem_status = self.io.copy_dmem(descriptor).map_err(Error::Service)?;
        let hardware = read32_checked(&mut self.io, 0x108).map_err(Error::Register)?;
        let (transfer, entry) = falcon_imem::bootloader_transfer(metadata, code, hardware)
            .map_err(Error::Bootloader)?;
        falcon_imem::load(&mut self.io, code, transfer, max_words).map_err(Error::Bootloader)?;
        self.io.write32(0x40, 0xfe).map_err(Error::Register)?;
        self.io.write32(0x104, entry).map_err(Error::Register)?;
        self.io.start().map_err(Error::Unavailable)?;
        self.io.engine().running = true;
        let status = self
            .io
            .wait_finish(&mut self.ownership)
            .map_err(Error::Service)?;
        // Original restores this register and both flags after executed wait errors
        // too. An unavailable service above keeps partial state for actual recovery.
        self.io.write32(4, saved_dma).map_err(Error::Register)?;
        self.io.engine().reset_flag_a = flag_a;
        self.io.engine().reset_flag_b = flag_b;
        if status == NvStatus::OK
            && (self.ownership.vm.is_some()
                || self.ownership.image.is_some()
                || self.io.engine().running
                || self.io.engine().virtual_dma)
        {
            return Err(Error::OwnershipIncomplete);
        }
        Ok(Receipt {
            executed_status: status,
            dmem_status,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::le::idx;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Event {
        GateClock,
        ResetHold(bool),
        DelayUs,
        Write32(u32, u32),
        BindInstance(u32, u32),
        LegacyDmaSetup,
        CopyDmem,
        Start,
        WaitFinish,
    }

    struct MockBootloader {
        metadata: [u8; 16],
        metadata_len: usize,
        code: [u8; 512],
        code_len: usize,
    }

    impl MockBootloader {
        fn valid(tag: u32, bytes: u32) -> Self {
            let mut metadata = [0u8; 16];
            idx::put_u32(&mut metadata, 0, tag);
            idx::put_u32(&mut metadata, 12, bytes);
            let mut code = [0u8; 512];
            for (i, b) in code.iter_mut().enumerate() {
                *b = (i as u8).wrapping_mul(3).wrapping_add(1);
            }
            Self {
                metadata,
                metadata_len: 16,
                code,
                code_len: bytes as usize,
            }
        }
    }

    struct MockBootIo {
        engine: EngineState,
        clock_present: Result<bool, u32>,
        bootloader: Option<MockBootloader>,
        saved_dma_reg: u32,
        hwcfg_reg: u32,
        mapped_addr: u64,
        bind_clears_virtual_dma: bool,
        dmem_status: NvStatus,
        wait_status: ServiceResult<NvStatus, u32>,
        wait_clears_ownership: bool,
        events: [Option<Event>; 128],
        event_count: usize,
        saw_privileged_during_reset: bool,
        saw_restored_privileged_at_delay: bool,
        captured_dmem: [u8; 0x54],
    }

    impl MockBootIo {
        fn new(bootloader: MockBootloader) -> Self {
            Self {
                engine: EngineState {
                    busy: false,
                    privileged: false,
                    reset_flag_a: true,
                    reset_flag_b: true,
                    virtual_dma: false,
                    second_mapping: true,
                    running: false,
                },
                clock_present: Ok(true),
                bootloader: Some(bootloader),
                saved_dma_reg: 0x1357_2468,
                hwcfg_reg: 16, // 16 * 256 = 4096 bytes of IMEM
                mapped_addr: 0x0000_0001_2345_6000,
                bind_clears_virtual_dma: false,
                dmem_status: NvStatus::OK,
                wait_status: Ok(NvStatus::OK),
                wait_clears_ownership: true,
                events: [None; 128],
                event_count: 0,
                saw_privileged_during_reset: true,
                saw_restored_privileged_at_delay: false,
                captured_dmem: [0u8; 0x54],
            }
        }

        fn push(&mut self, event: Event) {
            assert!(
                self.event_count < self.events.len(),
                "MockBootIo event buffer overflow"
            );
            self.events[self.event_count] = Some(event);
            self.event_count += 1;
        }

        fn events(&self) -> &[Option<Event>] {
            &self.events[..self.event_count]
        }
    }

    impl RegisterIo for MockBootIo {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                4 => Ok(self.saved_dma_reg),
                0x108 => Ok(self.hwcfg_reg),
                _ => Err(NvStatus::INVALID_ARGUMENT),
            }
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.push(Event::Write32(offset, value));
            Ok(())
        }
    }

    impl BootIo for MockBootIo {
        type Unavailable = u32;
        type Bootloader = MockBootloader;
        type Image = u32;
        type Vm = u32;
        type Mapping = u64;

        fn engine(&mut self) -> &mut EngineState {
            &mut self.engine
        }

        fn clock_present(&mut self) -> Result<bool, Self::Unavailable> {
            self.clock_present
        }

        fn bootloader(&mut self) -> ServiceResult<Self::Bootloader, Self::Unavailable> {
            self.bootloader.take().ok_or(ServiceError::Unavailable(1))
        }

        fn metadata(owner: &Self::Bootloader) -> &[u8] {
            &owner.metadata[..owner.metadata_len]
        }

        fn code(owner: &Self::Bootloader) -> &[u8] {
            &owner.code[..owner.code_len]
        }

        fn gate_clock(&mut self) -> Result<(), Self::Unavailable> {
            assert!(self.engine.privileged);
            assert!(!self.engine.reset_flag_a && !self.engine.reset_flag_b);
            self.push(Event::GateClock);
            Ok(())
        }

        fn reset_hold(&mut self, hold: bool) -> Result<(), Self::Unavailable> {
            self.saw_privileged_during_reset &= self.engine.privileged;
            self.push(Event::ResetHold(hold));
            Ok(())
        }

        fn delay_one_microsecond(&mut self) -> Result<(), Self::Unavailable> {
            self.saw_restored_privileged_at_delay = !self.engine.privileged;
            self.push(Event::DelayUs);
            Ok(())
        }

        fn create_vm(&mut self) -> ServiceResult<Self::Vm, Self::Unavailable> {
            Ok(42)
        }

        fn map_image(
            &mut self,
            vm: &mut Self::Vm,
            _image: &Self::Image,
        ) -> ServiceResult<Self::Mapping, Self::Unavailable> {
            assert_eq!(*vm, 42);
            Ok(self.mapped_addr)
        }

        fn mapped_address(mapping: &Self::Mapping) -> u64 {
            *mapping
        }

        fn bind_instance(
            &mut self,
            vm: &mut Self::Vm,
            dma_index: u32,
        ) -> Result<(), Self::Unavailable> {
            self.push(Event::BindInstance(*vm, dma_index));
            if self.bind_clears_virtual_dma {
                self.engine.virtual_dma = false;
            }
            Ok(())
        }

        fn legacy_dma_setup(&mut self) -> Result<(), Self::Unavailable> {
            self.push(Event::LegacyDmaSetup);
            Ok(())
        }

        fn copy_dmem(
            &mut self,
            descriptor: &[u8; 0x54],
        ) -> ServiceResult<NvStatus, Self::Unavailable> {
            self.push(Event::CopyDmem);
            self.captured_dmem = *descriptor;
            Ok(self.dmem_status)
        }

        fn start(&mut self) -> Result<(), Self::Unavailable> {
            self.push(Event::Start);
            Ok(())
        }

        fn wait_finish(
            &mut self,
            ownership: &mut Ownership<Self::Vm, Self::Mapping>,
        ) -> ServiceResult<NvStatus, Self::Unavailable> {
            assert!(self.engine.running);
            self.push(Event::WaitFinish);
            if self.wait_clears_ownership {
                ownership.vm = None;
                ownership.image = None;
                self.engine.running = false;
                self.engine.virtual_dma = false;
            }
            match &self.wait_status {
                Ok(s) => Ok(*s),
                Err(ServiceError::Executed(s)) => Err(ServiceError::Executed(*s)),
                Err(ServiceError::Unavailable(e)) => Err(ServiceError::Unavailable(*e)),
            }
        }
    }

    #[test]
    fn launch_preflight_rejections_occur_before_any_hardware_mutation_and_quarantine() {
        // Missing clock -> Service(Executed(0x56))
        let mut io = MockBootIo::new(MockBootloader::valid(2, 256));
        io.clock_present = Ok(false);
        let mut boot = Bootstrap::new(io);
        assert_eq!(boot.phase(), Phase::New);
        assert!(boot.with_recovery(|_, _| 1u32).is_none());
        let mut desc = [0u8; 0x54];
        assert_eq!(
            boot.launch(&mut desc, &0, 64),
            Err(Error::Service(ServiceError::Executed(NvStatus(0x56))))
        );
        assert_eq!(boot.phase(), Phase::Failed);
        assert_eq!(boot.io().events(), &[]);
        assert_eq!(boot.launch(&mut desc, &0, 64), Err(Error::Quarantined));
        assert_eq!(boot.with_recovery(|_, _| 7u32), Some(7));

        // Busy engine -> Service(Executed(99))
        let mut io = MockBootIo::new(MockBootloader::valid(2, 256));
        io.engine.busy = true;
        let mut boot = Bootstrap::new(io);
        assert_eq!(
            boot.launch(&mut desc, &0, 64),
            Err(Error::Service(ServiceError::Executed(NvStatus(99))))
        );
        assert_eq!(boot.io().events(), &[]);

        // Short metadata -> Bootloader(Bounds)
        let mut bl = MockBootloader::valid(2, 256);
        bl.metadata_len = 12;
        let mut boot = Bootstrap::new(MockBootIo::new(bl));
        assert_eq!(
            boot.launch(&mut desc, &0, 64),
            Err(Error::Bootloader(falcon_imem::Error::Bounds))
        );
        assert_eq!(boot.io().events(), &[]);

        // Unaligned size -> Service(Executed(0x40))
        let mut bl = MockBootloader::valid(2, 256);
        idx::put_u32(&mut bl.metadata, 12, 260);
        let mut boot = Bootstrap::new(MockBootIo::new(bl));
        assert_eq!(
            boot.launch(&mut desc, &0, 128),
            Err(Error::Service(ServiceError::Executed(NvStatus(0x40))))
        );
        assert_eq!(boot.io().events(), &[]);

        // Zero size or size > code.len() -> Bootloader(Bounds), no hardware writes, quarantined
        let mut bl = MockBootloader::valid(2, 256);
        idx::put_u32(&mut bl.metadata, 12, 0);
        let mut boot = Bootstrap::new(MockBootIo::new(bl));
        assert_eq!(
            boot.launch(&mut desc, &0, 64),
            Err(Error::Bootloader(falcon_imem::Error::Bounds))
        );
        assert_eq!(boot.phase(), Phase::Failed);
        assert_eq!(boot.io().events(), &[]);
        assert_eq!(boot.launch(&mut desc, &0, 64), Err(Error::Quarantined));

        let mut bl = MockBootloader::valid(2, 256);
        bl.code_len = 128;
        let mut boot = Bootstrap::new(MockBootIo::new(bl));
        assert_eq!(
            boot.launch(&mut desc, &0, 64),
            Err(Error::Bootloader(falcon_imem::Error::Bounds))
        );
        assert_eq!(boot.phase(), Phase::Failed);
        assert_eq!(boot.io().events(), &[]);
        assert_eq!(boot.launch(&mut desc, &0, 64), Err(Error::Quarantined));

        // Over max_words budget -> Bootloader(Budget)
        let mut boot = Bootstrap::new(MockBootIo::new(MockBootloader::valid(2, 256)));
        assert_eq!(
            boot.launch(&mut desc, &0, 63),
            Err(Error::Bootloader(falcon_imem::Error::Budget))
        );
        assert_eq!(boot.io().events(), &[]);
    }

    #[test]
    fn launch_virtual_dma_executes_exact_sequence_and_restores_saved_state() {
        let bl = MockBootloader::valid(5, 256);
        let expected_code = bl.code;
        let mut io = MockBootIo::new(bl);
        io.dmem_status = NvStatus(0x11);
        let mut boot = Bootstrap::new(io);
        let mut desc = [0u8; 0x54];
        idx::put_u64(&mut desc, 0x40, 0x200);

        let receipt = boot
            .launch(&mut desc, &9, 64)
            .expect("virtual DMA launch must succeed");
        assert_eq!(
            receipt,
            Receipt {
                executed_status: NvStatus::OK,
                dmem_status: NvStatus(0x11),
            }
        );
        assert_eq!(boot.phase(), Phase::Complete);
        assert!(boot.ownership().vm.is_none());
        assert!(boot.ownership().image.is_none());
        assert!(boot.io().saw_privileged_during_reset);
        assert!(boot.io().saw_restored_privileged_at_delay);
        assert!(boot.io().engine.reset_flag_a);
        assert!(boot.io().engine.reset_flag_b);
        assert!(!boot.io().engine.second_mapping);
        assert!(!boot.io().engine.running);
        assert!(!boot.io().engine.virtual_dma);
        assert_eq!(idx::u64(&desc, 0x24), 0x0000_0001_2345_6000);
        assert_eq!(idx::u64(&desc, 0x40), 0x0000_0001_2345_6200);
        assert_eq!(boot.io().captured_dmem, desc);

        let prefix = [
            Some(Event::GateClock),
            Some(Event::ResetHold(true)),
            Some(Event::ResetHold(false)),
            Some(Event::ResetHold(true)),
            Some(Event::DelayUs),
            Some(Event::Write32(0x14, u32::MAX)),
            Some(Event::Write32(4, 0)),
            Some(Event::BindInstance(42, 1)),
            Some(Event::CopyDmem),
            // IMEM load control (dest = (16 - 1) * 256 = 0x0f00) + tag 5
            Some(Event::Write32(0x180, 0x0100_0f00)),
            Some(Event::Write32(0x188, 5)),
        ];
        let suffix = [
            Some(Event::Write32(0x40, 0xfe)),
            Some(Event::Write32(0x104, 5 << 8)),
            Some(Event::Start),
            Some(Event::WaitFinish),
            Some(Event::Write32(4, 0x1357_2468)),
        ];
        let events = boot.io().events();
        assert_eq!(events.len(), prefix.len() + 64 + suffix.len());
        assert_eq!(&events[..prefix.len()], &prefix);
        for word_idx in 0..64 {
            let expected_word = idx::u32(&expected_code, word_idx * 4);
            assert_eq!(
                events[prefix.len() + word_idx],
                Some(Event::Write32(0x184, expected_word)),
                "IMEM payload word {word_idx} mismatch"
            );
        }
        assert_eq!(&events[prefix.len() + 64..], &suffix);
        assert_eq!(boot.launch(&mut desc, &9, 64), Err(Error::Quarantined));
    }

    #[test]
    fn launch_handles_legacy_dma_fallback_incomplete_ownership_and_executed_wait_error() {
        // Legacy DMA path + OwnershipIncomplete when wait_finish leaves tokens behind
        let mut io = MockBootIo::new(MockBootloader::valid(1, 256));
        io.bind_clears_virtual_dma = true;
        io.wait_clears_ownership = false;
        let mut boot = Bootstrap::new(io);
        let mut desc = [0u8; 0x54];
        assert_eq!(
            boot.launch(&mut desc, &3, 64),
            Err(Error::OwnershipIncomplete)
        );
        assert_eq!(boot.phase(), Phase::Failed);
        assert_eq!(boot.ownership().vm, Some(42));
        assert_eq!(boot.ownership().image, Some(0x0000_0001_2345_6000));
        assert!(boot.io().events().contains(&Some(Event::Write32(0x10c, 0))));
        assert!(boot.io().events().contains(&Some(Event::LegacyDmaSetup)));
        let recovered = boot.with_recovery(|_, own| (own.vm.take(), own.image.take()));
        assert_eq!(recovered, Some((Some(42), Some(0x0000_0001_2345_6000))));

        // Executed non-OK wait status restores saved DMA/flags and marks Phase::Failed
        let mut io = MockBootIo::new(MockBootloader::valid(1, 256));
        io.wait_status = Ok(NvStatus(0x22));
        io.wait_clears_ownership = false;
        let mut boot = Bootstrap::new(io);
        let receipt = boot
            .launch(&mut desc, &3, 64)
            .expect("executed wait error returns Receipt");
        assert_eq!(receipt.executed_status, NvStatus(0x22));
        assert_eq!(boot.phase(), Phase::Failed);
        assert!(boot.io().engine.reset_flag_a && boot.io().engine.reset_flag_b);
        assert_eq!(
            boot.io().events().last(),
            Some(&Some(Event::Write32(4, 0x1357_2468)))
        );
    }

    #[test]
    fn launch_fails_closed_on_pri_fault_and_bus_loss_in_saved_dma_and_hwcfg() {
        for bad in [0xffff_ffff, 0xbad0_0000, 0xbadf_5040] {
            let mut io = MockBootIo::new(MockBootloader::valid(1, 256));
            io.saved_dma_reg = bad;
            let mut boot = Bootstrap::new(io);
            let mut desc = [0u8; 0x54];
            assert_eq!(
                boot.launch(&mut desc, &3, 64),
                Err(Error::Register(crate::rmapi::status::INVALID_STATE))
            );
            assert_eq!(boot.phase(), Phase::Failed);
            assert!(boot.ownership().vm.is_none());
            assert!(boot.ownership().image.is_none());
            assert!(!boot.io().events().contains(&Some(Event::Write32(4, 0))));
            assert!(!boot.io().events().contains(&Some(Event::Start)));

            let mut io = MockBootIo::new(MockBootloader::valid(1, 256));
            io.hwcfg_reg = bad;
            let mut boot = Bootstrap::new(io);
            let mut desc = [0u8; 0x54];
            assert_eq!(
                boot.launch(&mut desc, &3, 64),
                Err(Error::Register(crate::rmapi::status::INVALID_STATE))
            );
            assert_eq!(boot.phase(), Phase::Failed);
            assert!(boot.ownership().vm.is_some());
            assert!(boot.ownership().image.is_some());
            assert!(!boot.io().events().iter().any(|ev| matches!(
                ev,
                Some(Event::Write32(0x40 | 0x104 | 0x180 | 0x184 | 0x188, _))
            )));
            assert!(!boot.io().events().contains(&Some(Event::Start)));
        }
    }
}
