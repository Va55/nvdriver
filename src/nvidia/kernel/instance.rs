//! Concrete Linux coherent system-memory instance block preparation.
//! This owner never installs a channel or performs VRAM/GPU TLB operations.
use crate::dma::LinuxDma;
use nv_rs_core::{
    dma::Manager,
    mmu::instance::{self, InstancePin, UnpublishedInstance, Update},
};
pub struct LinuxInstance {
    block: UnpublishedInstance<LinuxDma, 1>,
    closed: bool,
}
impl LinuxInstance {
    #[inline(always)]
    pub fn new(manager: Manager<LinuxDma, 1>) -> Self {
        Self {
            block: UnpublishedInstance::new(manager),
            closed: false,
        }
    }
    pub fn initialize(&mut self) -> Result<(), instance::Error> {
        if self.closed {
            return Err(instance::Error::State);
        }
        self.block.initialize()
    }
    pub fn commit(&mut self, update: Update) -> Result<(), instance::Error> {
        if self.closed {
            return Err(instance::Error::State);
        }
        self.block.commit(update)
    }
    pub fn commit_words(
        &mut self,
        words: &[nv_rs_core::mmu::ramin::Word],
    ) -> Result<(), instance::Error> {
        if self.closed {
            return Err(instance::Error::State);
        }
        self.block.commit_words(words)
    }
    /// Pinned Nouveau v5.15 GV100 join plus exact580 GP100/GV100 PDB encodings.
    /// Only4K leaves are admitted by its enclosing small-page VM. No root or
    /// channel is installed; all writes target this unpublished coherent block.
    pub fn initialize_gv100_small_vm(
        &mut self,
        root_dma: u64,
        limit_exclusive: u64,
    ) -> Result<(), instance::Error> {
        use nv_rs_core::mmu::ramin::{
            self, Aperture, AtsDescriptor, BaseFeatures, RootDescriptor, Target, Word,
        };
        if limit_exclusive == 0 || limit_exclusive > 1u64 << 49 || limit_exclusive & 4095 != 0 {
            return Err(instance::Error::InvalidPatch);
        }
        let root = RootDescriptor {
            dma_address: root_dma,
            aperture: Aperture::SystemCoherent,
            volatile: true,
        };
        let features = BaseFeatures {
            version2: true,
            big_page_64k: true,
        };
        let base = ramin::encode_pdb(Some(root), Target::Base, false, features)
            .map_err(|_| instance::Error::InvalidPatch)?;
        self.commit(instance::Update {
            pdb: base,
            va_limit: Some(instance::VaLimit {
                offset: 0x208,
                value: limit_exclusive - 1,
            }),
            ats: Some(
                ramin::encode_ats_field(
                    Some(AtsDescriptor {
                        enabled: false,
                        pasid: 0,
                    }),
                    Target::Base,
                )
                .map_err(|_| instance::Error::InvalidPatch)?,
            ),
            magic: None,
        })?;
        for index in 0..64 {
            let target = Target::Subcontext(index);
            let pdb = ramin::encode_pdb(
                if index == 0 { Some(root) } else { None },
                target,
                false,
                features,
            )
            .map_err(|_| instance::Error::InvalidPatch)?;
            let ats = ramin::encode_ats_field(
                if index == 0 {
                    Some(AtsDescriptor {
                        enabled: false,
                        pasid: 0,
                    })
                } else {
                    None
                },
                target,
            )
            .map_err(|_| instance::Error::InvalidPatch)?;
            self.commit_words(&[pdb.high, pdb.low, ats])?;
        }
        self.commit_words(&[
            Word {
                offset: 0x298,
                value: 1,
            },
            Word {
                offset: 0x29c,
                value: 0,
            },
        ])
    }
    pub fn recover(&mut self) -> Result<(), instance::Error> {
        if self.closed {
            return Err(instance::Error::State);
        }
        self.block.recover()
    }
    pub fn flush_system_memory(&mut self) -> Result<(), instance::Error> {
        if self.closed {
            return Err(instance::Error::State);
        }
        self.block.flush_system_memory()
    }
    pub fn dma_address(&self) -> Result<u64, instance::Error> {
        if self.closed {
            return Err(instance::Error::State);
        }
        self.block.dma_address()
    }
    pub fn read_unpublished(
        &mut self,
        offset: u64,
        bytes: &mut [u8],
    ) -> Result<(), instance::Error> {
        if self.closed {
            return Err(instance::Error::State);
        }
        self.block.read_unpublished(offset, bytes)
    }
    pub fn freeze(&mut self) -> Result<InstancePin, instance::Error> {
        if self.closed {
            return Err(instance::Error::State);
        }
        self.block.freeze()
    }
    /// # Safety
    /// Remove every GPU/channel reference and wait for all GPU work/instance
    /// fetches before thaw. A CPU full fence or DMA barrier is not GPU completion.
    pub unsafe fn thaw_after_gpu_quiescence(
        &mut self,
        pin: InstancePin,
    ) -> Result<(), (instance::Error, InstancePin)> {
        self.block.thaw_after_quiescence(pin)
    }
    pub fn close(&mut self) -> Result<(), instance::Error> {
        if self.closed {
            return Err(instance::Error::State);
        }
        self.block.drain()?;
        self.block
            .backend_mut_if_empty()?
            .close_in_place()
            .map_err(|e| instance::Error::Dma(nv_rs_core::dma::Error::Backend(e)))?;
        self.closed = true;
        Ok(())
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;
    use core::ffi::c_void;
    use nv_rs_core::dma::Constraints;
    use nv_rs_core::mmu::ramin::{
        self, Aperture, BaseFeatures, RootDescriptor, Target, Word,
    };

    unsafe extern "C" {
        fn fixture_pci_create() -> *mut c_void;
        fn fixture_pci_close(pci: *mut c_void) -> i32;
        fn fixture_live_dma() -> u32;
        fn fixture_fail_context_closes(count: u32);
    }

    struct FixtureReset;
    impl Drop for FixtureReset {
        fn drop(&mut self) {
            // SAFETY: Resets single-threaded mock DMA close failure counter after each test.
            unsafe { fixture_fail_context_closes(0) };
        }
    }

    fn new_test_instance() -> (*mut c_void, LinuxInstance) {
        // SAFETY: `fixture_pci_create` allocates a live host-mock PCI lease for this test.
        let pci = unsafe { fixture_pci_create() };
        assert!(!pci.is_null());
        // SAFETY: `pci` is a live mock PCI lease with 40-bit DMA mask.
        let dma = unsafe { LinuxDma::from_owned_pci(pci, 40) }.expect("open mock dma");
        let manager = Manager::new(
            dma,
            Constraints {
                dma_bits: 40,
                max_segment_bytes: 1 << 30,
                segment_boundary_mask: u64::MAX,
            },
        )
        .expect("manager");
        (pci, LinuxInstance::new(manager))
    }

    #[test]
    fn gv100_small_vm_validates_bounds_and_encodes_base_and_subcontext_words() {
        let _reset = FixtureReset;
        let (pci, mut inst) = new_test_instance();
        assert_eq!(inst.initialize(), Ok(()));
        // Before flush_system_memory(), dma_address() and freeze() refuse with Error::State.
        assert_eq!(inst.dma_address(), Err(instance::Error::State));
        assert_eq!(inst.freeze().err(), Some(instance::Error::State));

        // Invalid limits and misaligned root_dma fail with InvalidPatch.
        for bad_limit in [0u64, 4097, (1u64 << 49) + 4096] {
            assert_eq!(
                inst.initialize_gv100_small_vm(0x0010_0000, bad_limit),
                Err(instance::Error::InvalidPatch)
            );
        }
        assert_eq!(
            inst.initialize_gv100_small_vm(0x0010_0123, 0x0040_0000),
            Err(instance::Error::InvalidPatch)
        );

        let root_dma = 0x0010_0000u64;
        let limit_exclusive = 0x0040_0000u64;
        assert_eq!(
            inst.initialize_gv100_small_vm(root_dma, limit_exclusive),
            Ok(())
        );
        assert_eq!(inst.flush_system_memory(), Ok(()));
        let dma_addr = inst.dma_address().expect("dma_address after flush");
        assert_ne!(dma_addr, 0);

        // Verify VA limit at 0x208, subcontext valid mask at 0x298/0x29c, and base PDB words.
        let mut limit_bytes = [0u8; 8];
        assert_eq!(inst.read_unpublished(0x208, &mut limit_bytes), Ok(()));
        assert_eq!(
            nv_rs_core::le::idx::u64(&limit_bytes, 0),
            limit_exclusive - 1
        );

        let mut sc_mask = [0u8; 8];
        assert_eq!(inst.read_unpublished(0x298, &mut sc_mask), Ok(()));
        assert_eq!(nv_rs_core::le::idx::u32(&sc_mask, 0), 1);
        assert_eq!(nv_rs_core::le::idx::u32(&sc_mask, 4), 0);

        let expected_base = ramin::encode_pdb(
            Some(RootDescriptor {
                dma_address: root_dma,
                aperture: Aperture::SystemCoherent,
                volatile: true,
            }),
            Target::Base,
            false,
            BaseFeatures {
                version2: true,
                big_page_64k: true,
            },
        )
        .expect("encode base pdb");
        let mut word_buf = [0u8; 4];
        assert_eq!(
            inst.read_unpublished(u64::from(expected_base.low.offset), &mut word_buf),
            Ok(())
        );
        assert_eq!(
            nv_rs_core::le::idx::u32(&word_buf, 0),
            expected_base.low.value
        );
        assert_eq!(
            inst.read_unpublished(u64::from(expected_base.high.offset), &mut word_buf),
            Ok(())
        );
        assert_eq!(
            nv_rs_core::le::idx::u32(&word_buf, 0),
            expected_base.high.value
        );

        assert_eq!(inst.close(), Ok(()));
        assert_eq!(
            // SAFETY: `fixture_live_dma` reads a plain test counter.
            unsafe { fixture_live_dma() },
            0
        );
        // SAFETY: `pci` was allocated by `fixture_pci_create` and all DMA contexts are closed.
        assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
    }

    #[test]
    fn freeze_thaw_close_retry_and_post_close_state_guards() {
        let _reset = FixtureReset;
        let (pci, mut inst) = new_test_instance();
        assert_eq!(inst.initialize(), Ok(()));
        assert_eq!(
            inst.initialize_gv100_small_vm(0x0020_0000, 0x0080_0000),
            Ok(())
        );
        assert_eq!(inst.flush_system_memory(), Ok(()));

        // Freeze blocks mutations and close until quiescence thaw.
        let pin = inst.freeze().expect("freeze");
        assert!(inst
            .commit_words(&[Word {
                offset: 0x29c,
                value: 0,
            }])
            .is_err());
        assert!(inst.close().is_err());

        // SAFETY: No hardware GPU or channel fetches exist in this mock unit test.
        assert!(unsafe { inst.thaw_after_gpu_quiescence(pin) }.is_ok());

        // Transient DMA context close failure keeps instance open for retry.
        // SAFETY: Configures single-threaded mock DMA close failure counter.
        unsafe { fixture_fail_context_closes(1) };
        assert!(matches!(inst.close(), Err(instance::Error::Dma(_))));

        // Retry closes cleanly and every subsequent operation rejects with Error::State.
        assert_eq!(inst.close(), Ok(()));
        assert_eq!(inst.close(), Err(instance::Error::State));
        assert_eq!(inst.initialize(), Err(instance::Error::State));
        assert_eq!(
            inst.commit_words(&[Word {
                offset: 0x298,
                value: 1,
            }]),
            Err(instance::Error::State)
        );
        assert_eq!(inst.recover(), Err(instance::Error::State));
        assert_eq!(inst.flush_system_memory(), Err(instance::Error::State));
        assert_eq!(inst.dma_address(), Err(instance::Error::State));
        let mut buf = [0u8; 4];
        assert_eq!(inst.read_unpublished(0, &mut buf), Err(instance::Error::State));
        assert_eq!(inst.freeze().err(), Some(instance::Error::State));

        assert_eq!(
            // SAFETY: `fixture_live_dma` reads a plain test counter.
            unsafe { fixture_live_dma() },
            0
        );
        // SAFETY: `pci` was allocated by `fixture_pci_create` and all DMA contexts are closed.
        assert_eq!(unsafe { fixture_pci_close(pci) }, 0);
    }
}

