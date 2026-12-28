//! Original016741 HS-image framebuffer allocation/copy prefix. Address space2
//! is FBMEM, not SYS. Real VRAM allocation and CPU mapping are mandatory leaves;
//! coherent SYS DMA is not substituted. This grants no authentication token.
use nv_rs_abi::NvStatus;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub bytes: u32,
    pub alignment: u32,
    pub contiguous: bool,
    pub cache_type: u32,
    pub flags: u64,
    pub usage: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceError<E> {
    Unavailable(E),
    Executed(NvStatus),
}
pub trait VramIo {
    type Allocation;
    type Mapping;
    type Unavailable;
    /// Original043694 descriptor creation, explicitly FBMEM2. On error no new
    /// allocation/descriptor may escape; original043694 cleans its own failures.
    fn create(
        &mut self,
        request: Request,
    ) -> Result<Self::Allocation, ServiceError<Self::Unavailable>>;
    /// Original043691. Partial backing on error remains owned by allocation.
    fn allocate(
        &mut self,
        allocation: &mut Self::Allocation,
    ) -> Result<(), ServiceError<Self::Unavailable>>;
    /// Original043739(...,0), no mapping may escape an error.
    fn map_cpu(
        &mut self,
        allocation: &mut Self::Allocation,
    ) -> Result<Self::Mapping, ServiceError<Self::Unavailable>>;
    /// Original052695 bounded whole rounded-image copy. Errors retain mapping and
    /// any partial writes, and cannot be interpreted as a completed image.
    fn copy(
        &mut self,
        mapping: &mut Self::Mapping,
        source: &[u8],
    ) -> Result<(), ServiceError<Self::Unavailable>>;
    /// Original043773(...,0x10). On error mapping must stay owned and retriable.
    fn unmap_cpu(
        &mut self,
        allocation: &mut Self::Allocation,
        mapping: &mut Self::Mapping,
        flags: u32,
    ) -> Result<(), ServiceError<Self::Unavailable>>;
    /// Original043704 then043699; failed release retains the descriptor/token.
    fn release(
        &mut self,
        allocation: &mut Self::Allocation,
    ) -> Result<(), ServiceError<Self::Unavailable>>;
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error<E> {
    Size,
    Padding,
    Service(ServiceError<E>),
}
pub struct Failure<B: VramIo> {
    pub error: Error<B::Unavailable>,
    pub retained: Image<B>,
}
#[must_use = "retain failed VRAM/mapping tokens and explicitly close after hardware users are drained"]
pub struct Image<B: VramIo> {
    allocation: Option<B::Allocation>,
    mapping: Option<B::Mapping>,
    bytes: u32,
    copied: bool,
}
impl<B: VramIo> Image<B> {
    pub fn prepare(io: &mut B, declared: u32, padded: &[u8]) -> Result<Self, Failure<B>> {
        let mut image = Self {
            allocation: None,
            mapping: None,
            bytes: 0,
            copied: false,
        };
        match image.build(io, declared, padded) {
            Ok(()) => Ok(image),
            Err(error) => Err(Failure {
                error,
                retained: image,
            }),
        }
    }
    fn build(
        &mut self,
        io: &mut B,
        declared: u32,
        padded: &[u8],
    ) -> Result<(), Error<B::Unavailable>> {
        if declared == 0 {
            return Err(Error::Size);
        }
        let bytes = declared
            .checked_add(255)
            .map(|n| n & !255)
            .ok_or(Error::Size)?;
        let source = padded.get(..bytes as usize).ok_or(Error::Padding)?;
        self.allocation = Some(
            io.create(Request {
                bytes,
                alignment: 256,
                contiguous: true,
                cache_type: 1,
                flags: 0,
                usage: 0x82,
            })
            .map_err(Error::Service)?,
        );
        self.bytes = bytes;
        let allocation = self.allocation.as_mut().unwrap();
        io.allocate(allocation).map_err(Error::Service)?;
        self.mapping = Some(io.map_cpu(allocation).map_err(Error::Service)?);
        io.copy(self.mapping.as_mut().unwrap(), source)
            .map_err(Error::Service)?;
        io.unmap_cpu(allocation, self.mapping.as_mut().unwrap(), 0x10)
            .map_err(Error::Service)?;
        self.mapping = None;
        self.copied = true;
        Ok(())
    }
    /// Only the owning real VRAM descriptor can be passed to the selected Falcon
    /// mapper028379. A raw physical, CPU or DMA address cannot stand in for its VA.
    pub fn allocation(&self) -> Option<&B::Allocation> {
        if self.copied {
            self.allocation.as_ref()
        } else {
            None
        }
    }
    pub fn bytes(&self) -> u32 {
        self.bytes
    }
    pub fn close(&mut self, io: &mut B) -> Result<(), Error<B::Unavailable>> {
        self.copied = false;
        if let Some(allocation) = self.allocation.as_mut() {
            if let Some(mapping) = self.mapping.as_mut() {
                io.unmap_cpu(allocation, mapping, 0x10)
                    .map_err(Error::Service)?;
                self.mapping = None;
            }
            io.release(allocation).map_err(Error::Service)?;
            self.allocation = None;
            self.bytes = 0;
        }
        Ok(())
    }
}
/// Real016953 per-region framebuffer allocation path. Size/alignment and policy
/// must come from actual016940 request aggregation and selected ACR state. This
/// does not invent engine requests, protected ranges or hardware WPR ownership.
#[derive(Clone, Copy)]
pub struct RegionSpec {
    pub bytes: u32,
    pub alignment: u32,
    pub shadow: bool,
    pub backup: bool,
}
pub struct RegionFailure<B: VramIo> {
    pub error: Error<B::Unavailable>,
    pub cleanup_error: Option<Error<B::Unavailable>>,
    pub retained: Region<B>,
}
#[must_use = "retain actual region allocations until WPR/Falcon users are drained and release completes"]
pub struct Region<B: VramIo> {
    allocations: [Option<B::Allocation>; 3],
    bytes: u32,
    complete: bool,
}
impl<B: VramIo> Region<B> {
    /// This is explicitly the primary-FBMEM branch (actualACR392==0). A system
    /// primary requires its own system owner/path, not a framebuffer substitution.
    pub fn allocate_framebuffer(io: &mut B, spec: RegionSpec) -> Result<Self, RegionFailure<B>> {
        let mut region = Self {
            allocations: [None, None, None],
            bytes: 0,
            complete: false,
        };
        match region.build(io, spec) {
            Ok(()) => Ok(region),
            Err(error) => {
                let cleanup_error = region.close(io).err();
                Err(RegionFailure {
                    error,
                    cleanup_error,
                    retained: region,
                })
            }
        }
    }
    fn build(&mut self, io: &mut B, spec: RegionSpec) -> Result<(), Error<B::Unavailable>> {
        if spec.bytes == 0 || !spec.alignment.is_power_of_two() {
            return Err(Error::Size);
        }
        self.bytes = spec
            .bytes
            .checked_add(spec.alignment - 1)
            .map(|bytes| bytes & !(spec.alignment - 1))
            .ok_or(Error::Size)?;
        for index in 0..3 {
            if index == 1 && !spec.shadow || index == 2 && !spec.backup {
                continue;
            }
            self.allocations[index] = Some(
                io.create(Request {
                    bytes: self.bytes,
                    alignment: spec.alignment,
                    contiguous: true,
                    cache_type: 1,
                    flags: 4,
                    usage: 0x16 + index as u32,
                })
                .map_err(Error::Service)?,
            );
            io.allocate(self.allocations[index].as_mut().unwrap())
                .map_err(Error::Service)?;
        }
        if spec.backup {
            self.allocations.swap(0, 2)
        }
        self.complete = true;
        Ok(())
    }
    pub fn primary(&self) -> Option<&B::Allocation> {
        if self.complete {
            self.allocations[0].as_ref()
        } else {
            None
        }
    }
    pub fn shadow(&self) -> Option<&B::Allocation> {
        if self.complete {
            self.allocations[1].as_ref()
        } else {
            None
        }
    }
    pub fn bytes(&self) -> u32 {
        self.bytes
    }
    pub fn close(&mut self, io: &mut B) -> Result<(), Error<B::Unavailable>> {
        self.complete = false;
        for allocation in &mut self.allocations {
            if let Some(token) = allocation.as_mut() {
                io.release(token).map_err(Error::Service)?;
                *allocation = None;
            }
        }
        self.bytes = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Event {
        Create(u32, u32, u64, u32), // (bytes, alignment, flags, usage)
        Allocate(u32),
        Map(u32),
        Copy(u32, usize),
        Unmap(u32, u32), // (alloc_id, flags)
        Release(u32),
    }

    struct MockVram {
        next_id: u32,
        fail_alloc_at: Option<u32>,
        fail_copy: bool,
        fail_unmap_once: bool,
        fail_release_once: bool,
        events: [Option<Event>; 24],
        len: usize,
        copied_first: u8,
        copied_last: u8,
    }

    impl MockVram {
        fn new() -> Self {
            Self {
                next_id: 1,
                fail_alloc_at: None,
                fail_copy: false,
                fail_unmap_once: false,
                fail_release_once: false,
                events: [None; 24],
                len: 0,
                copied_first: 0,
                copied_last: 0,
            }
        }

        fn push(&mut self, event: Event) {
            self.events[self.len] = Some(event);
            self.len += 1;
        }

        fn log(&self) -> &[Option<Event>] {
            &self.events[..self.len]
        }
    }

    impl VramIo for MockVram {
        type Allocation = u32;
        type Mapping = u32;
        type Unavailable = u8;

        fn create(&mut self, request: Request) -> Result<u32, ServiceError<u8>> {
            assert!(request.contiguous);
            assert_eq!(request.cache_type, 1);
            let id = self.next_id;
            self.next_id += 1;
            self.push(Event::Create(
                request.bytes,
                request.alignment,
                request.flags,
                request.usage,
            ));
            Ok(id)
        }

        fn allocate(&mut self, allocation: &mut u32) -> Result<(), ServiceError<u8>> {
            self.push(Event::Allocate(*allocation));
            if self.fail_alloc_at == Some(*allocation) {
                return Err(ServiceError::Executed(NvStatus(0x1a)));
            }
            Ok(())
        }

        fn map_cpu(&mut self, allocation: &mut u32) -> Result<u32, ServiceError<u8>> {
            self.push(Event::Map(*allocation));
            Ok(*allocation)
        }

        fn copy(&mut self, mapping: &mut u32, source: &[u8]) -> Result<(), ServiceError<u8>> {
            self.push(Event::Copy(*mapping, source.len()));
            if self.fail_copy {
                return Err(ServiceError::Unavailable(5));
            }
            self.copied_first = source[0];
            self.copied_last = source[source.len() - 1];
            Ok(())
        }

        fn unmap_cpu(
            &mut self,
            allocation: &mut u32,
            mapping: &mut u32,
            flags: u32,
        ) -> Result<(), ServiceError<u8>> {
            assert_eq!(*allocation, *mapping);
            self.push(Event::Unmap(*allocation, flags));
            if self.fail_unmap_once {
                self.fail_unmap_once = false;
                return Err(ServiceError::Unavailable(6));
            }
            Ok(())
        }

        fn release(&mut self, allocation: &mut u32) -> Result<(), ServiceError<u8>> {
            self.push(Event::Release(*allocation));
            if self.fail_release_once {
                self.fail_release_once = false;
                return Err(ServiceError::Unavailable(7));
            }
            Ok(())
        }
    }

    #[test]
    fn image_prepare_validates_size_padding_rounds_to_256_and_closes_cleanly() {
        let mut io = MockVram::new();
        let buf = [0u8; 255];

        // Zero size and u32::MAX rounding overflow return Error::Size without touching io.
        for bad in [0, u32::MAX] {
            let mut fail = match Image::prepare(&mut io, bad, &buf) {
                Ok(_) => panic!("invalid declared size must fail"),
                Err(f) => f,
            };
            assert_eq!(fail.error, Error::Size);
            assert_eq!(fail.retained.allocation(), None);
            assert_eq!(fail.retained.bytes(), 0);
            assert_eq!(fail.retained.close(&mut io), Ok(()));
        }

        // Short padded buffer returns Error::Padding without touching io.
        let mut fail = match Image::prepare(&mut io, 1, &buf) {
            Ok(_) => panic!("short padded buffer must fail"),
            Err(f) => f,
        };
        assert_eq!(fail.error, Error::Padding);
        assert_eq!(fail.retained.close(&mut io), Ok(()));
        assert_eq!(io.len, 0);

        // Happy path: declared=257 rounds up to 512, copies only first 512 bytes, unmaps with 0x10.
        let mut padded = [0x22u8; 520];
        padded[0] = 0xaa;
        padded[511] = 0xbb;
        padded[512] = 0xcc;
        let mut img = Image::prepare(&mut io, 257, &padded)
            .ok()
            .expect("Image::prepare succeeds");
        assert_eq!(img.bytes(), 512);
        assert_eq!(img.allocation(), Some(&1));
        assert_eq!((io.copied_first, io.copied_last), (0xaa, 0xbb));
        assert_eq!(img.close(&mut io), Ok(()));
        assert_eq!(img.allocation(), None);
        assert_eq!(img.bytes(), 0);
        // Second close is idempotent and does not call release again.
        assert_eq!(img.close(&mut io), Ok(()));
        assert_eq!(
            io.log(),
            &[
                Some(Event::Create(512, 256, 0, 0x82)),
                Some(Event::Allocate(1)),
                Some(Event::Map(1)),
                Some(Event::Copy(1, 512)),
                Some(Event::Unmap(1, 0x10)),
                Some(Event::Release(1)),
            ]
        );
    }

    #[test]
    fn image_copy_failure_retains_mapping_and_retries_unmap_then_release_without_double_unmap() {
        let mut io = MockVram::new();
        io.fail_copy = true;
        let padded = [0u8; 256];
        let mut fail = match Image::prepare(&mut io, 100, &padded) {
            Ok(_) => panic!("copy failure must fail"),
            Err(f) => f,
        };
        assert_eq!(fail.error, Error::Service(ServiceError::Unavailable(5)));
        assert_eq!(fail.retained.allocation(), None);
        assert_eq!(fail.retained.bytes(), 256);

        // First close fails unmap_cpu (retains mapping + allocation);
        // second close succeeds unmap_cpu but fails release (clears mapping, retains allocation);
        // third close calls ONLY release and completes.
        io.fail_unmap_once = true;
        io.fail_release_once = true;
        assert_eq!(
            fail.retained.close(&mut io),
            Err(Error::Service(ServiceError::Unavailable(6)))
        );
        assert_eq!(
            fail.retained.close(&mut io),
            Err(Error::Service(ServiceError::Unavailable(7)))
        );
        assert_eq!(fail.retained.close(&mut io), Ok(()));
        assert_eq!(
            io.log(),
            &[
                Some(Event::Create(256, 256, 0, 0x82)),
                Some(Event::Allocate(1)),
                Some(Event::Map(1)),
                Some(Event::Copy(1, 256)),
                Some(Event::Unmap(1, 0x10)),
                Some(Event::Unmap(1, 0x10)),
                Some(Event::Release(1)),
                Some(Event::Release(1)),
            ]
        );
    }

    #[test]
    fn region_allocate_framebuffer_handles_bounds_backup_swap_and_cleanup_retry() {
        let mut io = MockVram::new();

        // Invalid specs: zero bytes, non-power-of-two alignment, rounding overflow.
        for bad in [
            RegionSpec {
                bytes: 0,
                alignment: 256,
                shadow: false,
                backup: false,
            },
            RegionSpec {
                bytes: 256,
                alignment: 300,
                shadow: false,
                backup: false,
            },
            RegionSpec {
                bytes: u32::MAX,
                alignment: 256,
                shadow: false,
                backup: false,
            },
        ] {
            let mut fail = match Region::allocate_framebuffer(&mut io, bad) {
                Ok(_) => panic!("invalid spec must fail"),
                Err(f) => f,
            };
            assert_eq!(fail.error, Error::Size);
            assert_eq!(fail.cleanup_error, None);
            assert_eq!(fail.retained.primary(), None);
            assert_eq!(fail.retained.close(&mut io), Ok(()));
        }
        assert_eq!(io.len, 0);

        // Shadow + backup creates usages 0x16, 0x17, 0x18 and swaps backup into primary().
        let mut region = Region::allocate_framebuffer(
            &mut io,
            RegionSpec {
                bytes: 300,
                alignment: 256,
                shadow: true,
                backup: true,
            },
        )
        .ok()
        .expect("shadow+backup region succeeds");
        assert_eq!(region.bytes(), 512);
        assert_eq!(region.primary(), Some(&3));
        assert_eq!(region.shadow(), Some(&2));
        assert_eq!(region.close(&mut io), Ok(()));
        assert_eq!(region.primary(), None);
        assert_eq!(region.shadow(), None);
        assert_eq!(region.bytes(), 0);
        assert_eq!(
            io.log(),
            &[
                Some(Event::Create(512, 256, 4, 0x16)),
                Some(Event::Allocate(1)),
                Some(Event::Create(512, 256, 4, 0x17)),
                Some(Event::Allocate(2)),
                Some(Event::Create(512, 256, 4, 0x18)),
                Some(Event::Allocate(3)),
                Some(Event::Release(3)),
                Some(Event::Release(2)),
                Some(Event::Release(1)),
            ]
        );

        // Allocation failure on slot 1 (shadow) triggers cleanup; a failed release is reported
        // via cleanup_error and retained for explicit retry.
        let mut io = MockVram::new();
        io.fail_alloc_at = Some(2);
        io.fail_release_once = true;
        let mut fail = match Region::allocate_framebuffer(
            &mut io,
            RegionSpec {
                bytes: 256,
                alignment: 256,
                shadow: true,
                backup: false,
            },
        ) {
            Ok(_) => panic!("injected 2nd allocate failure must fail"),
            Err(f) => f,
        };
        assert_eq!(
            fail.error,
            Error::Service(ServiceError::Executed(NvStatus(0x1a)))
        );
        assert_eq!(
            fail.cleanup_error,
            Some(Error::Service(ServiceError::Unavailable(7)))
        );
        assert_eq!(fail.retained.primary(), None);
        assert_eq!(fail.retained.close(&mut io), Ok(()));
        assert_eq!(
            io.log(),
            &[
                Some(Event::Create(256, 256, 4, 0x16)),
                Some(Event::Allocate(1)),
                Some(Event::Create(256, 256, 4, 0x17)),
                Some(Event::Allocate(2)),
                Some(Event::Release(1)), // failed once during auto-cleanup
                Some(Event::Release(1)), // retried
                Some(Event::Release(2)),
            ]
        );
    }
}
