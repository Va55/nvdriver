//! Selected016753 CPU-shadow branch, explicitly configured by original016731
//! registry RMAcrUseCeForShadowCopy low byte0. Real VRAM, physical addresses,
//! GPU-group ownership and CPU mappings are mandatory. No WPR-ready token.
use super::acr_image::ServiceError;
use core::num::NonZeroU64;
use nv_rs_abi::NvStatus;
pub type ServiceResult<T, E> = Result<T, ServiceError<E>>;
/// Actual primary/shadow allocations and016940 aggregate attributes. Ownership
/// is consumed into the session, so a failed map cannot outlive its region.
pub struct Region<A> {
    pub primary: A,
    pub shadow: Option<A>,
    pub attributes: [u32; 3],
}
pub struct RequestInfo {
    pub status: NvStatus,
    pub region: u32,
    pub offset: u32,
}
pub trait CpuCopyIo: Sized {
    type Allocation;
    type Mapping;
    type Buffer;
    type Group;
    type Gpu;
    type Unavailable;
    fn parent_identity(&self) -> Option<NonZeroU64>;
    fn bytes(&self, allocation: &Self::Allocation) -> Result<u64, Self::Unavailable>;
    fn physical_at(
        &mut self,
        allocation: &Self::Allocation,
        offset: u64,
    ) -> Result<u64, Self::Unavailable>;
    fn allocate_buffer(&mut self, bytes: u32) -> Result<Option<Self::Buffer>, Self::Unavailable>;
    fn release_buffer(&mut self, buffer: &mut Self::Buffer) -> Result<(), Self::Unavailable>;
    /// Must execute actual group ownership/iteration (031478/482/424) or the
    /// proven registered single-GPU case. Missing topology is not an empty group.
    fn begin_group(&mut self) -> Result<Self::Group, Self::Unavailable>;
    fn next_gpu(&mut self, group: &mut Self::Group)
        -> Result<Option<Self::Gpu>, Self::Unavailable>;
    fn should_copy(
        &mut self,
        group: &mut Self::Group,
        gpu: &Self::Gpu,
    ) -> Result<bool, Self::Unavailable>;
    fn end_group(&mut self, group: &mut Self::Group) -> Result<(), Self::Unavailable>;
    fn map(
        &mut self,
        gpu: &Self::Gpu,
        allocation: &mut Self::Allocation,
    ) -> Result<Option<Self::Mapping>, Self::Unavailable>;
    fn read(
        &mut self,
        mapping: &mut Self::Mapping,
        buffer: &mut Self::Buffer,
        bytes: u32,
    ) -> Result<(), Self::Unavailable>;
    fn write(
        &mut self,
        mapping: &mut Self::Mapping,
        buffer: &Self::Buffer,
        bytes: u32,
    ) -> Result<(), Self::Unavailable>;
    /// Failure must retain the live mapping token and its allocation/GPU lifetime.
    fn unmap(
        &mut self,
        allocation: &mut Self::Allocation,
        mapping: &mut Self::Mapping,
        flags: u32,
    ) -> Result<(), Self::Unavailable>;
    /// Actual016932 request-id1 lookup. Its executed failure is ignored by016753,
    /// but unavailable lookup remains an outer failure (never invented zeros).
    fn request_info(
        &mut self,
        regions: &[Option<Region<Self::Allocation>>; 2],
    ) -> ServiceResult<RequestInfo, Self::Unavailable>;
}
#[derive(Clone, Copy)]
pub struct Limits {
    pub max_copy_bytes: u32,
    pub max_group_gpus: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    New,
    Gathering,
    Complete,
    Failed,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Error<E> {
    Bounds,
    Budget,
    EmptyGroup,
    Quarantined,
    Unavailable(E),
    Executed(NvStatus),
    Service(ServiceError<E>),
}
pub struct Owners<M, T, G> {
    pub mapping: Option<M>,
    pub mapping_target: Option<(usize, bool)>,
    pub buffer: Option<T>,
    pub group: Option<G>,
}
pub struct Receipt {
    pub regions: u32,
    pub copied_gpus: u32,
    pub request_info_status: NvStatus,
}
#[must_use = "retain failed CPU mappings/group ownership and recover before releasing regions"]
pub struct Gather<B: CpuCopyIo> {
    io: B,
    regions: [Option<Region<B::Allocation>>; 2],
    owners: Owners<B::Mapping, B::Buffer, B::Group>,
    phase: Phase,
    copied_gpus: u32,
}
impl<B: CpuCopyIo> Gather<B> {
    pub fn new(io: B, regions: [Option<Region<B::Allocation>>; 2]) -> Self {
        Self {
            io,
            regions,
            owners: Owners {
                mapping: None,
                mapping_target: None,
                buffer: None,
                group: None,
            },
            phase: Phase::New,
            copied_gpus: 0,
        }
    }
    pub fn parent_identity(&self) -> Option<NonZeroU64> {
        self.io.parent_identity()
    }
    pub fn phase(&self) -> Phase {
        self.phase
    }
    pub fn io(&self) -> &B {
        &self.io
    }
    pub fn owners(&self) -> &Owners<B::Mapping, B::Buffer, B::Group> {
        &self.owners
    }
    pub fn with_recovery<R>(
        &mut self,
        operation: impl FnOnce(
            &mut B,
            &mut Owners<B::Mapping, B::Buffer, B::Group>,
            &mut [Option<Region<B::Allocation>>; 2],
        ) -> R,
    ) -> Option<R> {
        if matches!(self.phase, Phase::Failed | Phase::Complete) {
            Some(operation(&mut self.io, &mut self.owners, &mut self.regions))
        } else {
            None
        }
    }
    /// Caller must bind an actual registry-confirmed CPU-copy policy before this
    /// selected branch. The kernel CpuShadowPolicy wrapper enforces that binding.
    pub fn run_cpu_shadow(
        &mut self,
        output: &mut [u8; 0x78],
        limits: Limits,
    ) -> Result<Receipt, Error<B::Unavailable>> {
        if self.phase != Phase::New {
            return Err(Error::Quarantined);
        }
        self.phase = Phase::Gathering;
        let result = self.inner(output, limits);
        self.phase = if result.is_ok() {
            Phase::Complete
        } else {
            Phase::Failed
        };
        // Like original map-failure cleanup, release group/buffer after mappings are
        // drained. If execution is unavailable, every remaining token stays owned.
        if result.is_err() {
            let _ = self.cleanup();
        }
        result
    }
    fn cleanup(&mut self) -> Result<(), Error<B::Unavailable>> {
        if self.owners.mapping.is_none() {
            self.owners.mapping_target = None;
        }
        if let Some(mapping) = self.owners.mapping.as_mut() {
            let (index, shadow) = self.owners.mapping_target.ok_or(Error::Bounds)?;
            let region = self
                .regions
                .get_mut(index)
                .and_then(Option::as_mut)
                .ok_or(Error::Bounds)?;
            let allocation = if shadow {
                region.shadow.as_mut().ok_or(Error::Bounds)?
            } else {
                &mut region.primary
            };
            self.io
                .unmap(allocation, mapping, 0x10)
                .map_err(Error::Unavailable)?;
            self.owners.mapping = None;
            self.owners.mapping_target = None;
        }
        if let Some(group) = self.owners.group.as_mut() {
            self.io.end_group(group).map_err(Error::Unavailable)?;
            self.owners.group = None;
        }
        if let Some(buffer) = self.owners.buffer.as_mut() {
            self.io.release_buffer(buffer).map_err(Error::Unavailable)?;
            self.owners.buffer = None;
        }
        Ok(())
    }
    fn inner(
        &mut self,
        output: &mut [u8; 0x78],
        limits: Limits,
    ) -> Result<Receipt, Error<B::Unavailable>> {
        if self.regions[0].is_none() && self.regions[1].is_some() {
            return Err(Error::Bounds);
        }
        crate::le::idx::put_u32(output, 0x1c, 2); // actual016731→016916
        let mut count = 0;
        for index in 0..2 {
            let Some(region) = self.regions[index].as_mut() else {
                break;
            };
            count += 1;
            let bytes = self.io.bytes(&region.primary).map_err(Error::Unavailable)?;
            if bytes == 0 {
                return Err(Error::Bounds);
            }
            let start = self
                .io
                .physical_at(&region.primary, 0)
                .map_err(Error::Unavailable)?;
            let last = self
                .io
                .physical_at(&region.primary, bytes - 1)
                .map_err(Error::Unavailable)?;
            let end = last.wrapping_add(1);
            let at = 0x20 + index * 0x1c;
            for (word, value) in [
                (start >> 8) as u32,
                (end >> 8) as u32,
                index as u32 + 1,
                region.attributes[0],
                region.attributes[1],
                region.attributes[2],
            ]
            .into_iter()
            .enumerate()
            {
                crate::le::idx::put_u32(output, at + word * 4, value);
            }
            let Some(shadow) = region.shadow.as_mut() else {
                crate::le::idx::put_u32(output, at + 24, 0);
                continue;
            };
            let shadow_start = self.io.physical_at(shadow, 0).map_err(Error::Unavailable)?;
            crate::le::idx::put_u32(output, at + 24, (shadow_start >> 8) as u32);
            let copy_bytes = self.io.bytes(shadow).map_err(Error::Unavailable)?;
            if copy_bytes > u64::from(limits.max_copy_bytes)
                || copy_bytes > u64::from(u32::MAX)
                || limits.max_group_gpus == 0
            {
                return Err(Error::Budget);
            }
            self.owners.buffer = self
                .io
                .allocate_buffer(copy_bytes as u32)
                .map_err(Error::Unavailable)?;
            if self.owners.buffer.is_none() {
                return Err(Error::Executed(NvStatus(0x1a)));
            }
            self.owners.group = Some(self.io.begin_group().map_err(Error::Unavailable)?);
            let mut visited = 0;
            loop {
                let next = self
                    .io
                    .next_gpu(self.owners.group.as_mut().unwrap())
                    .map_err(Error::Unavailable)?;
                let Some(gpu) = next else {
                    if visited == 0 {
                        return Err(Error::EmptyGroup);
                    }
                    break;
                };
                if visited >= limits.max_group_gpus {
                    return Err(Error::Budget);
                }
                visited += 1;
                if !self
                    .io
                    .should_copy(self.owners.group.as_mut().unwrap(), &gpu)
                    .map_err(Error::Unavailable)?
                {
                    continue;
                }
                self.owners.mapping_target = Some((index, false));
                self.owners.mapping = self
                    .io
                    .map(&gpu, &mut region.primary)
                    .map_err(Error::Unavailable)?;
                if self.owners.mapping.is_none() {
                    return Err(Error::Executed(NvStatus(0x1a)));
                }
                self.io
                    .read(
                        self.owners.mapping.as_mut().unwrap(),
                        self.owners.buffer.as_mut().unwrap(),
                        copy_bytes as u32,
                    )
                    .map_err(Error::Unavailable)?;
                self.io
                    .unmap(
                        &mut region.primary,
                        self.owners.mapping.as_mut().unwrap(),
                        0x10,
                    )
                    .map_err(Error::Unavailable)?;
                self.owners.mapping = None;
                self.owners.mapping_target = None;
                self.owners.mapping_target = Some((index, true));
                self.owners.mapping = self.io.map(&gpu, shadow).map_err(Error::Unavailable)?;
                if self.owners.mapping.is_none() {
                    return Err(Error::Executed(NvStatus(0x1a)));
                }
                self.io
                    .write(
                        self.owners.mapping.as_mut().unwrap(),
                        self.owners.buffer.as_ref().unwrap(),
                        copy_bytes as u32,
                    )
                    .map_err(Error::Unavailable)?;
                self.io
                    .unmap(shadow, self.owners.mapping.as_mut().unwrap(), 0x10)
                    .map_err(Error::Unavailable)?;
                self.owners.mapping = None;
                self.owners.mapping_target = None;
                self.copied_gpus = self.copied_gpus.checked_add(1).ok_or(Error::Budget)?;
            }
            self.io
                .end_group(self.owners.group.as_mut().unwrap())
                .map_err(Error::Unavailable)?;
            self.owners.group = None;
            self.io
                .release_buffer(self.owners.buffer.as_mut().unwrap())
                .map_err(Error::Unavailable)?;
            self.owners.buffer = None;
        }
        // Selected+368=016963 is a proven return0. Original016932 clears both output
        // words then looks up request-id1; any executed nonzero result is diagnostic.
        crate::le::idx::zero(&mut output[0x10..0x18]);
        let info = self
            .io
            .request_info(&self.regions)
            .map_err(Error::Service)?;
        crate::le::idx::put_u32(output, 0x10, info.region);
        crate::le::idx::put_u32(output, 0x14, info.offset);
        Ok(Receipt {
            regions: count,
            copied_gpus: self.copied_gpus,
            request_info_status: info.status,
        })
    }
}
/// Actual constructed016949 request-list fields needed by016932. The embedded
/// suballocation descriptor must remain owned; no caller address substitutes.
pub struct Request<'a, A> {
    pub id: u32,
    pub state: u32,
    pub region: u32,
    pub allocation: &'a A,
}
pub fn request_id_one<B: CpuCopyIo>(
    io: &mut B,
    regions: &[Option<Region<B::Allocation>>; 2],
    requests: &[Request<'_, B::Allocation>],
) -> Result<RequestInfo, Error<B::Unavailable>> {
    let Some(request) = requests
        .iter()
        .find(|r| r.id == 1 && (r.state == 1 || r.state == 2))
    else {
        return Ok(RequestInfo {
            status: NvStatus(0x57),
            region: 0,
            offset: 0,
        });
    };
    let index = request.region.checked_sub(1).ok_or(Error::Bounds)? as usize;
    let region = regions
        .get(index)
        .and_then(Option::as_ref)
        .ok_or(Error::Bounds)?;
    let base = io
        .physical_at(&region.primary, 0)
        .map_err(Error::Unavailable)? as u32;
    let start = io
        .physical_at(request.allocation, 0)
        .map_err(Error::Unavailable)? as u32;
    if request.region != 1 {
        return Ok(RequestInfo {
            status: NvStatus(0x2c),
            region: 0,
            offset: 0,
        });
    }
    Ok(RequestInfo {
        status: NvStatus::OK,
        region: 1,
        offset: start.wrapping_sub(base),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::le::idx;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Alloc {
        id: u32,
        phys_base: u64,
        bytes: u64,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Event {
        AllocBuf(u32),
        ReleaseBuf,
        BeginGroup,
        EndGroup,
        Map(u32, u32),
        Read(u32, u32),
        Write(u32, u32),
        Unmap(u32, u32),
    }

    struct MockIo {
        parent: Option<NonZeroU64>,
        gpus: [Option<(u32, bool)>; 4],
        gpu_count: usize,
        alloc_returns_none: bool,
        fail_map_none_on: Option<u32>,
        fail_read_on: Option<u32>,
        fail_unmap: bool,
        req_info: ServiceResult<RequestInfo, u32>,
        events: [Option<Event>; 32],
        event_len: usize,
        last_buf_bytes: [u8; 4],
    }

    impl MockIo {
        fn new() -> Self {
            Self {
                parent: NonZeroU64::new(0xabcd),
                gpus: [Some((10, false)), Some((20, true)), None, None],
                gpu_count: 2,
                alloc_returns_none: false,
                fail_map_none_on: None,
                fail_read_on: None,
                fail_unmap: false,
                req_info: Ok(RequestInfo {
                    status: NvStatus::OK,
                    region: 1,
                    offset: 0x400,
                }),
                events: [None; 32],
                event_len: 0,
                last_buf_bytes: [0; 4],
            }
        }

        fn push(&mut self, event: Event) {
            if self.event_len < self.events.len() {
                self.events[self.event_len] = Some(event);
                self.event_len += 1;
            }
        }

        fn events(&self) -> &[Option<Event>] {
            &self.events[..self.event_len]
        }
    }

    impl CpuCopyIo for MockIo {
        type Allocation = Alloc;
        type Mapping = u32;
        type Buffer = u32;
        type Group = usize;
        type Gpu = (u32, bool);
        type Unavailable = u32;

        fn parent_identity(&self) -> Option<NonZeroU64> {
            self.parent
        }

        fn bytes(&self, allocation: &Self::Allocation) -> Result<u64, Self::Unavailable> {
            Ok(allocation.bytes)
        }

        fn physical_at(
            &mut self,
            allocation: &Self::Allocation,
            offset: u64,
        ) -> Result<u64, Self::Unavailable> {
            Ok(allocation.phys_base.wrapping_add(offset))
        }

        fn allocate_buffer(
            &mut self,
            bytes: u32,
        ) -> Result<Option<Self::Buffer>, Self::Unavailable> {
            self.push(Event::AllocBuf(bytes));
            if self.alloc_returns_none {
                Ok(None)
            } else {
                Ok(Some(bytes))
            }
        }

        fn release_buffer(&mut self, _buffer: &mut Self::Buffer) -> Result<(), Self::Unavailable> {
            self.push(Event::ReleaseBuf);
            Ok(())
        }

        fn begin_group(&mut self) -> Result<Self::Group, Self::Unavailable> {
            self.push(Event::BeginGroup);
            Ok(0)
        }

        fn next_gpu(
            &mut self,
            group: &mut Self::Group,
        ) -> Result<Option<Self::Gpu>, Self::Unavailable> {
            if *group >= self.gpu_count {
                return Ok(None);
            }
            let item = self.gpus[*group];
            *group += 1;
            Ok(item)
        }

        fn should_copy(
            &mut self,
            _group: &mut Self::Group,
            gpu: &Self::Gpu,
        ) -> Result<bool, Self::Unavailable> {
            Ok(gpu.1)
        }

        fn end_group(&mut self, _group: &mut Self::Group) -> Result<(), Self::Unavailable> {
            self.push(Event::EndGroup);
            Ok(())
        }

        fn map(
            &mut self,
            gpu: &Self::Gpu,
            allocation: &mut Self::Allocation,
        ) -> Result<Option<Self::Mapping>, Self::Unavailable> {
            self.push(Event::Map(gpu.0, allocation.id));
            if self.fail_map_none_on == Some(allocation.id) {
                Ok(None)
            } else {
                Ok(Some(allocation.id))
            }
        }

        fn read(
            &mut self,
            mapping: &mut Self::Mapping,
            buffer: &mut Self::Buffer,
            bytes: u32,
        ) -> Result<(), Self::Unavailable> {
            self.push(Event::Read(*mapping, bytes));
            if self.fail_read_on == Some(*mapping) {
                return Err(77);
            }
            *buffer = *mapping;
            idx::put_u32(&mut self.last_buf_bytes, 0, *mapping);
            Ok(())
        }

        fn write(
            &mut self,
            mapping: &mut Self::Mapping,
            buffer: &Self::Buffer,
            bytes: u32,
        ) -> Result<(), Self::Unavailable> {
            assert_eq!(*buffer, idx::u32(&self.last_buf_bytes, 0));
            self.push(Event::Write(*mapping, bytes));
            Ok(())
        }

        fn unmap(
            &mut self,
            allocation: &mut Self::Allocation,
            mapping: &mut Self::Mapping,
            flags: u32,
        ) -> Result<(), Self::Unavailable> {
            assert_eq!(allocation.id, *mapping);
            self.push(Event::Unmap(*mapping, flags));
            if self.fail_unmap {
                Err(88)
            } else {
                Ok(())
            }
        }

        fn request_info(
            &mut self,
            _regions: &[Option<Region<Self::Allocation>>; 2],
        ) -> ServiceResult<RequestInfo, Self::Unavailable> {
            match &self.req_info {
                Ok(info) => Ok(RequestInfo {
                    status: info.status,
                    region: info.region,
                    offset: info.offset,
                }),
                Err(ServiceError::Executed(s)) => Err(ServiceError::Executed(*s)),
                Err(ServiceError::Unavailable(e)) => Err(ServiceError::Unavailable(*e)),
            }
        }
    }

    fn alloc(id: u32, phys_base: u64, bytes: u64) -> Alloc {
        Alloc {
            id,
            phys_base,
            bytes,
        }
    }

    #[test]
    fn run_cpu_shadow_encodes_regions_copies_selected_gpus_and_quarantines() {
        let mut io = MockIo::new();
        io.req_info = Ok(RequestInfo {
            status: NvStatus(0x57),
            region: 1,
            offset: 0x1200,
        });
        let regions = [
            Some(Region {
                primary: alloc(1, 0x0010_0000, 0x1000),
                shadow: Some(alloc(2, 0x0020_0000, 0x400)),
                attributes: [0x11, 0x22, 0x33],
            }),
            Some(Region {
                primary: alloc(3, 0x0030_0000, 0x2000),
                shadow: None,
                attributes: [0x44, 0x55, 0x66],
            }),
        ];
        let mut gather = Gather::new(io, regions);
        assert_eq!(gather.parent_identity(), NonZeroU64::new(0xabcd));
        assert_eq!(gather.phase(), Phase::New);
        assert!(gather.with_recovery(|_, _, _| 1u32).is_none());

        let mut output = [0xaau8; 0x78];
        let receipt = gather
            .run_cpu_shadow(
                &mut output,
                Limits {
                    max_copy_bytes: 0x400,
                    max_group_gpus: 2,
                },
            )
            .expect("cpu shadow gather must succeed");
        assert_eq!(receipt.regions, 2);
        assert_eq!(receipt.copied_gpus, 1);
        assert_eq!(receipt.request_info_status, NvStatus(0x57));
        assert_eq!(gather.phase(), Phase::Complete);
        assert!(gather.owners().mapping.is_none());
        assert!(gather.owners().mapping_target.is_none());
        assert!(gather.owners().group.is_none());
        assert!(gather.owners().buffer.is_none());

        // Header + request_info words
        assert_eq!(idx::u32(&output, 0x1c), 2);
        assert_eq!(idx::u32(&output, 0x10), 1);
        assert_eq!(idx::u32(&output, 0x14), 0x1200);

        // Region 0 entry at 0x20 (start>>8, end>>8, index=1, attrs, shadow>>8)
        assert_eq!(idx::u32(&output, 0x20), 0x1000);
        assert_eq!(idx::u32(&output, 0x24), 0x1010);
        assert_eq!(idx::u32(&output, 0x28), 1);
        assert_eq!(idx::u32(&output, 0x2c), 0x11);
        assert_eq!(idx::u32(&output, 0x30), 0x22);
        assert_eq!(idx::u32(&output, 0x34), 0x33);
        assert_eq!(idx::u32(&output, 0x38), 0x2000);

        // Region 1 entry at 0x3c (no shadow -> 0)
        assert_eq!(idx::u32(&output, 0x3c), 0x3000);
        assert_eq!(idx::u32(&output, 0x40), 0x3020);
        assert_eq!(idx::u32(&output, 0x44), 2);
        assert_eq!(idx::u32(&output, 0x48), 0x44);
        assert_eq!(idx::u32(&output, 0x4c), 0x55);
        assert_eq!(idx::u32(&output, 0x50), 0x66);
        assert_eq!(idx::u32(&output, 0x54), 0);

        assert_eq!(
            gather.io().events(),
            &[
                Some(Event::AllocBuf(0x400)),
                Some(Event::BeginGroup),
                Some(Event::Map(20, 1)),
                Some(Event::Read(1, 0x400)),
                Some(Event::Unmap(1, 0x10)),
                Some(Event::Map(20, 2)),
                Some(Event::Write(2, 0x400)),
                Some(Event::Unmap(2, 0x10)),
                Some(Event::EndGroup),
                Some(Event::ReleaseBuf),
            ]
        );

        // Re-running a completed Gather is rejected with Quarantined.
        assert_eq!(
            gather
                .run_cpu_shadow(
                    &mut output,
                    Limits {
                        max_copy_bytes: 0x400,
                        max_group_gpus: 2,
                    },
                )
                .err(),
            Some(Error::Quarantined)
        );
    }

    #[test]
    fn run_cpu_shadow_rejects_invalid_inputs_cleans_up_and_retains_failed_unmap_for_recovery() {
        let mut out = [0u8; 0x78];
        let limits = Limits {
            max_copy_bytes: 0x400,
            max_group_gpus: 2,
        };

        // Hole in region array [None, Some(_)] -> Bounds
        let mut g = Gather::new(
            MockIo::new(),
            [
                None,
                Some(Region {
                    primary: alloc(1, 0x1000, 0x100),
                    shadow: None,
                    attributes: [0; 3],
                }),
            ],
        );
        assert_eq!(
            g.run_cpu_shadow(&mut out, limits).err(),
            Some(Error::Bounds)
        );
        assert_eq!(g.phase(), Phase::Failed);

        // Zero-byte primary -> Bounds
        let mut g = Gather::new(
            MockIo::new(),
            [
                Some(Region {
                    primary: alloc(1, 0x1000, 0),
                    shadow: None,
                    attributes: [0; 3],
                }),
                None,
            ],
        );
        assert_eq!(
            g.run_cpu_shadow(&mut out, limits).err(),
            Some(Error::Bounds)
        );

        // Shadow exceeds max_copy_bytes -> Budget
        let mut g = Gather::new(
            MockIo::new(),
            [
                Some(Region {
                    primary: alloc(1, 0x1000, 0x1000),
                    shadow: Some(alloc(2, 0x2000, 0x800)),
                    attributes: [0; 3],
                }),
                None,
            ],
        );
        assert_eq!(
            g.run_cpu_shadow(&mut out, limits).err(),
            Some(Error::Budget)
        );

        // Buffer OOM -> Executed(0x1a)
        let mut io = MockIo::new();
        io.alloc_returns_none = true;
        let mut g = Gather::new(
            io,
            [
                Some(Region {
                    primary: alloc(1, 0x1000, 0x1000),
                    shadow: Some(alloc(2, 0x2000, 0x200)),
                    attributes: [0; 3],
                }),
                None,
            ],
        );
        assert_eq!(
            g.run_cpu_shadow(&mut out, limits).err(),
            Some(Error::Executed(NvStatus(0x1a)))
        );

        // Empty group -> EmptyGroup and cleanup ends group & releases buffer
        let mut io = MockIo::new();
        io.gpu_count = 0;
        let mut g = Gather::new(
            io,
            [
                Some(Region {
                    primary: alloc(1, 0x1000, 0x1000),
                    shadow: Some(alloc(2, 0x2000, 0x200)),
                    attributes: [0; 3],
                }),
                None,
            ],
        );
        assert_eq!(
            g.run_cpu_shadow(&mut out, limits).err(),
            Some(Error::EmptyGroup)
        );
        assert!(g.owners().group.is_none());
        assert!(g.owners().buffer.is_none());
        assert_eq!(
            g.io().events(),
            &[
                Some(Event::AllocBuf(0x200)),
                Some(Event::BeginGroup),
                Some(Event::EndGroup),
                Some(Event::ReleaseBuf),
            ]
        );

        // Map returning None on shadow -> Executed(0x1a), cleans up group & buffer
        let mut io = MockIo::new();
        io.fail_map_none_on = Some(2);
        let mut g = Gather::new(
            io,
            [
                Some(Region {
                    primary: alloc(1, 0x1000, 0x1000),
                    shadow: Some(alloc(2, 0x2000, 0x200)),
                    attributes: [0; 3],
                }),
                None,
            ],
        );
        assert_eq!(
            g.run_cpu_shadow(&mut out, limits).err(),
            Some(Error::Executed(NvStatus(0x1a)))
        );
        assert!(g.owners().mapping.is_none());
        assert!(g.owners().group.is_none());
        assert!(g.owners().buffer.is_none());

        // Read failure + unmap failure retains all live tokens for with_recovery
        let mut io = MockIo::new();
        io.fail_read_on = Some(1);
        io.fail_unmap = true;
        let mut g = Gather::new(
            io,
            [
                Some(Region {
                    primary: alloc(1, 0x1000, 0x1000),
                    shadow: Some(alloc(2, 0x2000, 0x200)),
                    attributes: [0; 3],
                }),
                None,
            ],
        );
        assert_eq!(
            g.run_cpu_shadow(&mut out, limits).err(),
            Some(Error::Unavailable(77))
        );
        assert_eq!(g.phase(), Phase::Failed);
        assert_eq!(
            g.io().events(),
            &[
                Some(Event::AllocBuf(0x200)),
                Some(Event::BeginGroup),
                Some(Event::Map(20, 1)),
                Some(Event::Read(1, 0x200)),
                Some(Event::Unmap(1, 0x10)),
            ]
        );
        assert_eq!(g.owners().mapping, Some(1));
        assert_eq!(g.owners().mapping_target, Some((0, false)));
        assert!(g.owners().group.is_some());
        assert!(g.owners().buffer.is_some());
        let recovered = g.with_recovery(|_, owners, _| {
            (
                owners.mapping.take(),
                owners.group.take(),
                owners.buffer.take(),
            )
        });
        assert_eq!(recovered, Some((Some(1), Some(2), Some(0x200))));
    }

    #[test]
    fn request_id_one_resolves_offset_and_validates_state_and_region_bounds() {
        let mut io = MockIo::new();
        let regions = [
            Some(Region {
                primary: alloc(1, 0x0010_0000, 0x4000),
                shadow: None,
                attributes: [0; 3],
            }),
            Some(Region {
                primary: alloc(2, 0x0020_0000, 0x4000),
                shadow: None,
                attributes: [0; 3],
            }),
        ];
        let sub_a = alloc(10, 0x0010_0800, 0x100);
        let sub_b = alloc(11, 0x0020_0400, 0x100);

        // No matching id==1 with state 1 or 2 -> 0x57
        let non_matching = [
            Request {
                id: 2,
                state: 1,
                region: 1,
                allocation: &sub_a,
            },
            Request {
                id: 1,
                state: 0,
                region: 1,
                allocation: &sub_a,
            },
            Request {
                id: 1,
                state: 3,
                region: 1,
                allocation: &sub_a,
            },
        ];
        let info = request_id_one(&mut io, &regions, &non_matching).unwrap();
        assert_eq!(info.status, NvStatus(0x57));
        assert_eq!((info.region, info.offset), (0, 0));

        // Region 0 or out-of-range -> Bounds
        let bad_region_zero = [Request {
            id: 1,
            state: 1,
            region: 0,
            allocation: &sub_a,
        }];
        assert_eq!(
            request_id_one(&mut io, &regions, &bad_region_zero).err(),
            Some(Error::Bounds)
        );
        let bad_region_three = [Request {
            id: 1,
            state: 2,
            region: 3,
            allocation: &sub_a,
        }];
        assert_eq!(
            request_id_one(&mut io, &regions, &bad_region_three).err(),
            Some(Error::Bounds)
        );

        // Region 2 exists -> 0x2c with zero region/offset
        let reg2 = [Request {
            id: 1,
            state: 2,
            region: 2,
            allocation: &sub_b,
        }];
        let info = request_id_one(&mut io, &regions, &reg2).unwrap();
        assert_eq!(info.status, NvStatus(0x2c));
        assert_eq!((info.region, info.offset), (0, 0));

        // Region 1 with state 2 -> OK with start - base offset
        let reg1 = [Request {
            id: 1,
            state: 2,
            region: 1,
            allocation: &sub_a,
        }];
        let info = request_id_one(&mut io, &regions, &reg1).unwrap();
        assert_eq!(info.status, NvStatus::OK);
        assert_eq!((info.region, info.offset), (1, 0x800));
    }
}
