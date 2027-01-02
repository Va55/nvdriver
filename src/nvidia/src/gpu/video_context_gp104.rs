// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! GP104 MSENC (`OBJMSENC` instances 0..=1) owner and shared channel-context transaction in `580.178.04`.

use crate::rmapi::status::{
    INVALID_ADDRESS, INVALID_CHANNEL, INVALID_OBJECT, INVALID_STATE, NO_MEMORY,
};
use core::sync::atomic::{AtomicU64, Ordering};
use nv_rs_abi::NvStatus;

pub const CONTEXT_BYTES: u32 = 0x1000;
pub const CONTEXT_ALIGNMENT: u32 = 0x100;

static NEXT_OWNER_ID: AtomicU64 = AtomicU64::new(1);

fn next_owner_id() -> Result<u64, NvStatus> {
    NEXT_OWNER_ID
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)
}

/// `_nv043743rm` selects both a `cpuCacheAttrib` (`0`=cached, `1`=uncached, `2`=default)
/// and an ordered MEMDESC placement list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextAperture {
    System,
    Framebuffer,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Gp104ContextLayout {
    FramebufferThenSystem,
    SystemCached,
    SystemUncached,
    Framebuffer,
}

impl Gp104ContextLayout {
    fn from_selector(selector: u8) -> Result<Self, NvStatus> {
        match selector {
            0 => Ok(Self::FramebufferThenSystem),
            1 => Ok(Self::SystemCached),
            2 => Ok(Self::SystemUncached),
            3 => Ok(Self::Framebuffer),
            _ => Err(NvStatus::INVALID_ARGUMENT),
        }
    }

    fn placement(self) -> (u32, &'static [ContextAperture]) {
        use ContextAperture::{Framebuffer, System};
        match self {
            Self::FramebufferThenSystem => (1, &[Framebuffer, System]),
            Self::SystemCached => (0, &[System]),
            Self::SystemUncached => (1, &[System]),
            Self::Framebuffer => (2, &[Framebuffer]),
        }
    }
}

/// Context descriptor recorded for `(channel, engine)` together with the
/// accounting identity of the [`Gp104EncoderOwner`] load that created it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecordedContext<D> {
    pub descriptor: D,
    pub owner_id: u64,
    pub load_generation: u64,
}

impl<D> RecordedContext<D> {
    const fn owned_by(&self, owner_id: u64, load_generation: u64) -> bool {
        self.owner_id == owner_id && self.load_generation == load_generation
    }
}

/// Operations supplied by the channel's memory and PFIFO owners. Context lookups
/// and records refer to the shared channel-group context keyed by Falcon engine.
pub trait Gp104VideoContextMemory {
    type Channel: Copy;
    type Descriptor: Copy;

    fn lookup(
        &mut self,
        channel: Self::Channel,
        engine: u32,
    ) -> Result<Option<RecordedContext<Self::Descriptor>>, NvStatus>;

    fn describe(
        &mut self,
        bytes: u32,
        alignment: u32,
        cpu_cache: u32,
    ) -> Result<Self::Descriptor, NvStatus>;

    fn attach_gpu(&mut self, descriptor: Self::Descriptor) -> Result<(), NvStatus>;

    /// Allocates the MEMDESC using tag `0x9a`, trying the apertures in order.
    fn allocate(
        &mut self,
        descriptor: Self::Descriptor,
        placements: &[ContextAperture],
    ) -> Result<(), NvStatus>;

    /// Maps for CPU, writes zero throughout the context, then unmaps the CPU view.
    fn clear_cpu(&mut self, descriptor: Self::Descriptor, bytes: u32) -> Result<(), NvStatus>;

    /// Failed insertion leaves any existing entry unchanged.
    fn record(
        &mut self,
        channel: Self::Channel,
        engine: u32,
        record: RecordedContext<Self::Descriptor>,
    ) -> Result<(), NvStatus>;

    /// Existing descriptors are reusable only after confirmed mapping.
    fn reusable(&mut self, descriptor: Self::Descriptor) -> bool;

    fn map_gpu(&mut self, channel: Self::Channel, engine: u32) -> Result<(), ContextMapError>;

    /// Tear down the mapped context before clearing the descriptor record.
    fn detach(&mut self, channel: Self::Channel, engine: u32) -> Result<(), NvStatus>;

    fn forget(&mut self, channel: Self::Channel, engine: u32);

    /// Release partial or complete backing, then destroy its descriptor.
    fn free(&mut self, descriptor: Self::Descriptor);
    fn destroy(&mut self, descriptor: Self::Descriptor);
}

/// The owning VAS retains this reservation if a written PTE cannot be revoked.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ContextMapError {
    pub status: NvStatus,
    pub retained_va: Option<u64>,
}

impl From<NvStatus> for ContextMapError {
    fn from(status: NvStatus) -> Self {
        Self {
            status,
            retained_va: None,
        }
    }
}

/// Physical mapping inputs retained until withdrawal of the programmed leaf.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ContextPage {
    pub aperture: ContextAperture,
    pub address: u64,
    pub cpu_cache: u32,
}

impl ContextPage {
    /// Default GP104 group `_nv026112rm` mapping from the actual MEMDESC.
    /// The physical encoder and decoder use uncompressed PITCH, R/W, unprivileged.
    pub fn leaf(self) -> Result<u64, NvStatus> {
        use crate::mmu::v2_map::{encode_v2_pte, KIND_PITCH, SYSMEM_PHYS_LIMIT, VIDMEM_PHYS_LIMIT};
        let (aperture, limit, volatile) = match self.aperture {
            ContextAperture::Framebuffer => (0, VIDMEM_PHYS_LIMIT, false),
            ContextAperture::System => (
                if self.cpu_cache == 0 { 2 } else { 3 },
                SYSMEM_PHYS_LIMIT,
                true,
            ),
        };
        if self.address >= limit || self.address & 0xfff != 0 {
            return Err(INVALID_ADDRESS);
        }
        Ok(encode_v2_pte(
            self.address,
            aperture,
            KIND_PITCH,
            false,
            volatile,
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoadState {
    Unloaded,
    ClassesQueried,
    Loaded,
}

/// Authorization emitted only after the selected engine's firmware has finished
/// loading and its retained class list contains the requested class.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Gp104ReadyMedia {
    owner_id: u64,
    descriptor: u32,
    class: u32,
    layout: Gp104ContextLayout,
    generation: u64,
}

impl Gp104ReadyMedia {
    pub const fn owner_id(self) -> u64 {
        self.owner_id
    }

    pub const fn descriptor(self) -> u32 {
        self.descriptor
    }

    pub const fn class(self) -> u32 {
        self.class
    }

    pub const fn generation(self) -> u64 {
        self.generation
    }
}

fn registered_classes_for_engine<'a>(
    rows: impl Iterator<Item = (u32, u32)> + 'a,
    descriptor: u32,
    suppressed: &'a [u32],
) -> impl Iterator<Item = u32> + 'a {
    let mut previous = 0u32;
    rows.filter_map(move |(class, engine)| {
        if engine != descriptor || suppressed.contains(&class) || class == previous {
            return None;
        }
        previous = class;
        Some(class)
    })
}

/// State of one of GP104's two MSENC Falcons. The caller accounts for Falcon
/// attach, load and unload independently of per-channel contexts.
pub struct Gp104EncoderOwner<B> {
    owner_id: u64,
    instance: u8,
    layout: Gp104ContextLayout,
    classes: Option<B>,
    state: LoadState,
    load_generation: u64,
    active_contexts: u32,
}

impl<B: AsMut<[u32]> + AsRef<[u32]>> Gp104EncoderOwner<B> {
    /// `_nv046276rm` and `_nv043743rm`. The class list is installed once the
    /// original initialization and load prerequisites are satisfied.
    pub fn new(instance: u8, pte_selector: u8) -> Result<Self, NvStatus> {
        if instance >= 2 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let layout = Gp104ContextLayout::from_selector(pte_selector)?;
        Ok(Self {
            owner_id: next_owner_id()?,
            instance,
            layout,
            classes: None,
            state: LoadState::Unloaded,
            load_generation: 0,
            active_contexts: 0,
        })
    }

    pub const fn owner_id(&self) -> u64 {
        self.owner_id
    }

    fn has_class(&self, class: u32) -> bool {
        self.classes
            .as_ref()
            .is_some_and(|classes| classes.as_ref().contains(&class))
    }

    /// Class-list portion of Falcon StateLoad. Both queries see the same
    /// registered rows under the caller's lock. The allocation outlives
    /// individual channels and is released at Falcon unload.
    pub fn load_registered_classes(
        &mut self,
        rows: impl Iterator<Item = (u32, u32)> + Clone,
        suppressed: &[u32],
        allocate_words: impl FnOnce(usize) -> Option<B>,
    ) -> Result<(), NvStatus> {
        if self.state != LoadState::Unloaded {
            return Err(NvStatus::STATE_IN_USE);
        }
        let engine = self.engine_key();
        let count = registered_classes_for_engine(rows.clone(), engine, suppressed).count();
        if count != 0 {
            let mut buffer = allocate_words(count).ok_or(NO_MEMORY)?;
            let words = buffer.as_mut();
            if words.len() != count {
                return Err(INVALID_STATE);
            }
            let mut written = 0usize;
            for (slot, class) in words
                .iter_mut()
                .zip(registered_classes_for_engine(rows, engine, suppressed))
            {
                *slot = class;
                written += 1;
            }
            if written != count {
                return Err(INVALID_STATE);
            }
            self.classes = Some(buffer);
        }
        self.state = LoadState::ClassesQueried;
        Ok(())
    }

    /// The common loader sets `Falcon+0x584` only after the selected boot method
    /// succeeds. A failed start leaves the class allocation owned for unload.
    pub fn finish_load(
        &mut self,
        start: impl FnOnce() -> Result<(), NvStatus>,
    ) -> Result<(), NvStatus> {
        if self.state != LoadState::ClassesQueried {
            return Err(INVALID_STATE);
        }
        let next_gen = self.load_generation.checked_add(1).ok_or(INVALID_STATE)?;
        start()?;
        self.load_generation = next_gen;
        self.state = LoadState::Loaded;
        Ok(())
    }

    /// Returns `true` when no active or retained media contexts block retirement.
    pub const fn can_retire(&self) -> bool {
        self.active_contexts == 0
    }

    pub fn retire(&mut self) -> Result<(), NvStatus> {
        if !self.can_retire() {
            return Err(NvStatus::STATE_IN_USE);
        }
        self.classes = None;
        self.state = LoadState::Unloaded;
        Ok(())
    }

    pub const fn engine_key(&self) -> u32 {
        0xe97b_6c00 | (self.instance as u32)
    }

    /// Produce an admission token tied to this owner lifetime, retained
    /// original class, layout, and current load generation. Context operations
    /// borrow this owner via [`Self::media_contexts`] so retirement cannot
    /// proceed while any context is live and foreign or stale tokens are rejected.
    pub fn ready_media(&self, class: u32) -> Option<Gp104ReadyMedia> {
        if self.state != LoadState::Loaded || !self.has_class(class) {
            return None;
        }
        Some(Gp104ReadyMedia {
            owner_id: self.owner_id,
            descriptor: self.engine_key(),
            class,
            layout: self.layout,
            generation: self.load_generation,
        })
    }

    /// Borrow an exclusive media-context handle backed by this encoder's
    /// single `active_contexts` counter. Fails with `INVALID_STATE` if the
    /// encoder is not currently `Loaded`, or if `ready` belongs to a different
    /// owner instance, engine instance, layout, or earlier load generation.
    pub fn media_contexts(
        &mut self,
        ready: Gp104ReadyMedia,
    ) -> Result<Gp104MediaContextOwner<'_, B>, NvStatus> {
        if self.state != LoadState::Loaded
            || self.owner_id != ready.owner_id
            || self.engine_key() != ready.descriptor
            || self.load_generation != ready.generation
            || self.layout != ready.layout
            || !self.has_class(ready.class)
        {
            return Err(INVALID_STATE);
        }
        Ok(Gp104MediaContextOwner { owner: self, ready })
    }

    /// `_nv028380rm` validates the attached owner and class, then constructs,
    /// clears, records and maps the shared channel-group context as needed.
    pub fn allocate<M: Gp104VideoContextMemory>(
        &mut self,
        memory: &mut M,
        channel: Option<M::Channel>,
        class: u32,
        fixed_context: bool,
    ) -> Result<(), NvStatus> {
        let channel = channel.ok_or(INVALID_CHANNEL)?;
        if self.state != LoadState::Loaded {
            return Err(INVALID_STATE);
        }
        if !self.has_class(class) {
            return Err(INVALID_OBJECT);
        }
        if fixed_context {
            return Ok(());
        }
        let engine = self.engine_key();
        allocate_context(
            memory,
            channel,
            engine,
            self.layout,
            self.owner_id,
            self.load_generation,
            &mut self.active_contexts,
        )
    }

    /// `_nv028474rm` lifetime. Keep the recorded buffer if the device may still
    /// reference it after a failed detach.
    pub fn release<M: Gp104VideoContextMemory>(
        &mut self,
        memory: &mut M,
        channel: M::Channel,
        fixed_context: bool,
    ) -> Result<(), NvStatus> {
        if fixed_context {
            return Ok(());
        }
        let engine = self.engine_key();
        release_context(
            memory,
            channel,
            engine,
            self.owner_id,
            self.load_generation,
            &mut self.active_contexts,
        )
    }
}

/// Exclusive media-context handle borrowed from [`Gp104EncoderOwner`].
/// Shares the encoder's authoritative `active_contexts` counter so `retire()`
/// returns `STATE_IN_USE` while any media context is live, and consecutive
/// handles from a copied [`Gp104ReadyMedia`] token stay consistent.
pub struct Gp104MediaContextOwner<'a, B> {
    owner: &'a mut Gp104EncoderOwner<B>,
    ready: Gp104ReadyMedia,
}

impl<B: AsMut<[u32]> + AsRef<[u32]>> Gp104MediaContextOwner<'_, B> {
    pub const fn ready(&self) -> Gp104ReadyMedia {
        self.ready
    }

    pub const fn is_idle(&self) -> bool {
        self.owner.active_contexts == 0
    }

    pub fn allocate<M: Gp104VideoContextMemory>(
        &mut self,
        memory: &mut M,
        channel: M::Channel,
        class: u32,
    ) -> Result<(), NvStatus> {
        if class != self.ready.class {
            return Err(INVALID_OBJECT);
        }
        allocate_context(
            memory,
            channel,
            self.ready.descriptor,
            self.ready.layout,
            self.ready.owner_id,
            self.ready.generation,
            &mut self.owner.active_contexts,
        )
    }

    pub fn release<M: Gp104VideoContextMemory>(
        &mut self,
        memory: &mut M,
        channel: M::Channel,
    ) -> Result<(), NvStatus> {
        release_context(
            memory,
            channel,
            self.ready.descriptor,
            self.ready.owner_id,
            self.ready.generation,
            &mut self.owner.active_contexts,
        )
    }
}

fn allocate_context<M: Gp104VideoContextMemory>(
    memory: &mut M,
    channel: M::Channel,
    engine: u32,
    layout: Gp104ContextLayout,
    owner_id: u64,
    load_generation: u64,
    active_contexts: &mut u32,
) -> Result<(), NvStatus> {
    if let Some(recorded) = memory.lookup(channel, engine)? {
        if !recorded.owned_by(owner_id, load_generation) || *active_contexts == 0 {
            return Err(INVALID_STATE);
        }
        return if memory.reusable(recorded.descriptor) {
            Ok(())
        } else {
            Err(INVALID_STATE)
        };
    }
    let next_active = active_contexts
        .checked_add(1)
        .ok_or(NvStatus::INSUFFICIENT_RESOURCES)?;
    let (cpu_cache, placements) = layout.placement();
    let descriptor = memory.describe(CONTEXT_BYTES, CONTEXT_ALIGNMENT, cpu_cache)?;
    let record = RecordedContext {
        descriptor,
        owner_id,
        load_generation,
    };
    let result = memory
        .attach_gpu(descriptor)
        .and_then(|()| memory.allocate(descriptor, placements))
        .and_then(|()| memory.clear_cpu(descriptor, CONTEXT_BYTES))
        .and_then(|()| memory.record(channel, engine, record));
    if let Err(error) = result {
        memory.free(descriptor);
        memory.destroy(descriptor);
        return Err(error);
    }
    if let Err(error) = memory.map_gpu(channel, engine) {
        if error.retained_va.is_some() {
            // Keep the memory descriptor and VA reservation until the VAS
            // owner confirms that a possibly visible mapping has gone.
            *active_contexts = next_active;
        } else {
            memory.forget(channel, engine);
            memory.free(descriptor);
            memory.destroy(descriptor);
        }
        return Err(error.status);
    }
    *active_contexts = next_active;
    Ok(())
}

fn release_context<M: Gp104VideoContextMemory>(
    memory: &mut M,
    channel: M::Channel,
    engine: u32,
    owner_id: u64,
    load_generation: u64,
    active_contexts: &mut u32,
) -> Result<(), NvStatus> {
    let Some(recorded) = memory.lookup(channel, engine)? else {
        return Ok(());
    };
    if !recorded.owned_by(owner_id, load_generation) || *active_contexts == 0 {
        return Err(INVALID_STATE);
    }
    memory.detach(channel, engine)?;
    memory.forget(channel, engine);
    memory.free(recorded.descriptor);
    memory.destroy(recorded.descriptor);
    *active_contexts -= 1;
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use self::std::vec::Vec;
    use super::*;

    const CLASS: u32 = 0xc2b7;
    const CHANNEL: u32 = 17;
    const ENGINE: u32 = 0xe97b_6c01;
    const DESCRIPTOR: u32 = 19;
    const TIMEOUT: NvStatus = NvStatus(0x65);

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Step {
        Lookup,
        Describe,
        AttachGpu,
        Allocate,
        MapCpu,
        UnmapCpu,
        Record,
        MapGpu,
        Detach,
        Forget,
        Free,
        Destroy,
    }

    #[derive(Default)]
    struct Memory {
        calls: Vec<Step>,
        fail: Option<Step>,
        recorded: Option<RecordedContext<u32>>,
        reusable: bool,
        retained_va_on_map_err: Option<u64>,
    }

    impl Memory {
        fn step(&mut self, op: Step) -> Result<(), NvStatus> {
            self.calls.push(op);
            if self.fail == Some(op) {
                Err(TIMEOUT)
            } else {
                Ok(())
            }
        }
    }

    impl Gp104VideoContextMemory for Memory {
        type Channel = u32;
        type Descriptor = u32;

        fn lookup(&mut self, ch: u32, eng: u32) -> Result<Option<RecordedContext<u32>>, NvStatus> {
            assert_eq!((ch, eng), (CHANNEL, ENGINE));
            self.step(Step::Lookup)?;
            Ok(self.recorded)
        }
        fn describe(&mut self, bytes: u32, align: u32, cpu_cache: u32) -> Result<u32, NvStatus> {
            assert_eq!((bytes, align, cpu_cache), (0x1000, 0x100, 2));
            self.step(Step::Describe)?;
            Ok(DESCRIPTOR)
        }
        fn attach_gpu(&mut self, desc: u32) -> Result<(), NvStatus> {
            assert_eq!(desc, DESCRIPTOR);
            self.step(Step::AttachGpu)
        }
        fn allocate(&mut self, desc: u32, pl: &[ContextAperture]) -> Result<(), NvStatus> {
            assert_eq!(
                (desc, pl),
                (DESCRIPTOR, &[ContextAperture::Framebuffer][..])
            );
            self.step(Step::Allocate)
        }
        fn clear_cpu(&mut self, desc: u32, bytes: u32) -> Result<(), NvStatus> {
            assert_eq!((desc, bytes), (DESCRIPTOR, 0x1000));
            self.step(Step::MapCpu)
                .map_err(|_| NvStatus::INSUFFICIENT_RESOURCES)?;
            self.step(Step::UnmapCpu)
        }
        fn record(
            &mut self,
            ch: u32,
            eng: u32,
            record: RecordedContext<u32>,
        ) -> Result<(), NvStatus> {
            assert_eq!((ch, eng, record.descriptor), (CHANNEL, ENGINE, DESCRIPTOR));
            assert!(self.recorded.is_none());
            self.step(Step::Record)?;
            self.recorded = Some(record);
            Ok(())
        }
        fn reusable(&mut self, desc: u32) -> bool {
            self.recorded.is_some_and(|r| r.descriptor == desc) && self.reusable
        }
        fn map_gpu(&mut self, ch: u32, eng: u32) -> Result<(), ContextMapError> {
            assert_eq!((ch, eng), (CHANNEL, ENGINE));
            assert!(self.recorded.is_some());
            match self.step(Step::MapGpu) {
                Ok(()) => {
                    self.reusable = true;
                    Ok(())
                }
                Err(status) => Err(ContextMapError {
                    status,
                    retained_va: self.retained_va_on_map_err,
                }),
            }
        }
        fn detach(&mut self, ch: u32, eng: u32) -> Result<(), NvStatus> {
            assert_eq!((ch, eng), (CHANNEL, ENGINE));
            assert!(self.recorded.is_some());
            self.step(Step::Detach)
        }
        fn forget(&mut self, ch: u32, eng: u32) {
            assert_eq!((ch, eng), (CHANNEL, ENGINE));
            assert!(self.recorded.is_some());
            self.calls.push(Step::Forget);
            self.recorded = None;
            self.reusable = false;
        }
        fn free(&mut self, desc: u32) {
            assert_eq!(desc, DESCRIPTOR);
            assert!(self.recorded.is_none());
            self.calls.push(Step::Free);
        }
        fn destroy(&mut self, desc: u32) {
            assert_eq!(desc, DESCRIPTOR);
            self.calls.push(Step::Destroy);
        }
    }

    fn loaded_owner() -> Gp104EncoderOwner<Vec<u32>> {
        let mut owner = Gp104EncoderOwner::new(1, 3).unwrap();
        owner
            .load_registered_classes([(CLASS, ENGINE)].into_iter(), &[], |c| {
                Some(std::vec![0u32; c])
            })
            .unwrap();
        owner.finish_load(|| Ok(())).unwrap();
        owner
    }

    #[test]
    fn gp104_media_leaf_matches_original_v2_writer_and_rejects_bad_addrs() {
        use ContextAperture::{Framebuffer, System};
        let mut page = ContextPage {
            aperture: Framebuffer,
            address: 0x7fdf79000,
            cpu_cache: 1,
        };
        assert_eq!(page.leaf(), Ok(0x7fdf7901));
        page.aperture = System;
        assert_eq!(page.leaf(), Ok(0x7fdf790f));
        page.cpu_cache = 2;
        assert_eq!(page.leaf(), Ok(0x7fdf790f));
        page.cpu_cache = 0;
        assert_eq!(page.leaf(), Ok(0x7fdf790d));
        // Max valid addresses at (limit - 0x1000) succeed; misaligned or at limit fail.
        assert!(ContextPage {
            aperture: Framebuffer,
            address: (1u64 << 37) - 0x1000,
            cpu_cache: 0
        }
        .leaf()
        .is_ok());
        assert!(ContextPage {
            aperture: System,
            address: (1u64 << 58) - 0x1000,
            cpu_cache: 1
        }
        .leaf()
        .is_ok());
        for bad in [
            ContextPage {
                aperture: Framebuffer,
                address: 0x1001,
                cpu_cache: 0,
            },
            ContextPage {
                aperture: System,
                address: 0x1001,
                cpu_cache: 0,
            },
            ContextPage {
                aperture: Framebuffer,
                address: 1u64 << 37,
                cpu_cache: 0,
            },
            ContextPage {
                aperture: System,
                address: 1u64 << 58,
                cpu_cache: 1,
            },
        ] {
            assert_eq!(bad.leaf(), Err(INVALID_ADDRESS));
        }
    }

    #[test]
    fn gp104_owner_placement_bounds_and_class_dedup_edges() {
        use crate::rmapi::providers::class_db::{records_for_arch, Stage};
        use ContextAperture::{Framebuffer, System};
        assert_eq!(
            Gp104EncoderOwner::<Vec<u32>>::new(2, 0).err(),
            Some(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            Gp104EncoderOwner::<Vec<u32>>::new(0, 4).err(),
            Some(NvStatus::INVALID_ARGUMENT)
        );
        for (sel, cache, pl) in [
            (0, 1, &[Framebuffer, System][..]),
            (1, 0, &[System][..]),
            (2, 1, &[System][..]),
            (3, 2, &[Framebuffer][..]),
        ] {
            for inst in 0..=1 {
                let owner = Gp104EncoderOwner::<Vec<u32>>::new(inst, sel).unwrap();
                assert_eq!(owner.engine_key(), 0xe97b_6c00 | u32::from(inst));
                assert_eq!(owner.layout.placement(), (cache, pl));
            }
        }
        // Adjacent duplicates collapsed, non-adjacent preserved, leading 0 skipped, suppressed/other ignored.
        let synthetic = [
            (0, ENGINE),
            (0xc2b7, ENGINE),
            (0xc2b7, ENGINE),
            (0xdead, ENGINE),
            (0xc2b7, ENGINE),
            (0xc1b7, 0xe97b_6c00),
            (0xc3b7, ENGINE),
            (0xc2b7, ENGINE),
        ];
        let dedup: Vec<u32> =
            registered_classes_for_engine(synthetic.into_iter(), ENGINE, &[0xdead]).collect();
        assert_eq!(dedup, [0xc2b7, 0xc3b7, 0xc2b7]);

        let gp104_rows: Vec<(u32, u32)> =
            records_for_arch([0x130, 4, 0xa1], Stage::Constructed).collect();
        let records = || gp104_rows.iter().copied();
        let mut owner = Gp104EncoderOwner::<Vec<u32>>::new(1, 3).unwrap();
        assert_eq!(owner.finish_load(|| Ok(())), Err(INVALID_STATE));
        assert_eq!(
            owner.load_registered_classes(records(), &[], |_| None),
            Err(NO_MEMORY)
        );
        assert_eq!(
            owner.load_registered_classes(records(), &[], |_| Some(Vec::new())),
            Err(INVALID_STATE)
        );
        owner
            .load_registered_classes(records(), &[], |n| Some(std::vec![0; n]))
            .unwrap();
        assert_eq!(owner.classes.as_deref(), Some(&[CLASS][..]));
        assert_eq!(owner.finish_load(|| Err(TIMEOUT)), Err(TIMEOUT));
        assert_eq!(
            owner.load_registered_classes(records(), &[], |_| panic!()),
            Err(NvStatus::STATE_IN_USE)
        );
        owner.finish_load(|| Ok(())).unwrap();
        assert_eq!(owner.finish_load(|| Ok(())), Err(INVALID_STATE));
        owner.retire().unwrap();
        owner
            .load_registered_classes(records(), &[CLASS], |_| panic!())
            .unwrap();
        owner.finish_load(|| Ok(())).unwrap();
        assert!(owner.ready_media(CLASS).is_none());
    }

    #[test]
    fn gp104_context_transaction_rollback_underflow_and_retained_va() {
        use Step::*;
        let seq = [
            Lookup, Describe, AttachGpu, Allocate, MapCpu, UnmapCpu, Record, MapGpu,
        ];
        for failure in [
            None,
            Some(Lookup),
            Some(Describe),
            Some(AttachGpu),
            Some(Allocate),
            Some(MapCpu),
            Some(UnmapCpu),
            Some(Record),
            Some(MapGpu),
        ] {
            let mut owner = loaded_owner();
            let mut mem = Memory {
                fail: failure,
                ..Memory::default()
            };
            assert_eq!(
                owner.allocate(&mut mem, None, CLASS, false),
                Err(INVALID_CHANNEL)
            );
            assert_eq!(
                owner.allocate(&mut mem, Some(CHANNEL), 0xc3b7, false),
                Err(INVALID_OBJECT)
            );
            assert_eq!(owner.allocate(&mut mem, Some(CHANNEL), CLASS, true), Ok(()));
            assert_eq!(owner.release(&mut mem, CHANNEL, true), Ok(()));
            assert!(mem.calls.is_empty());

            let res = owner.allocate(&mut mem, Some(CHANNEL), CLASS, false);
            if let Some(fail) = failure {
                let cut = seq.iter().position(|&s| s == fail).unwrap();
                let mut exp = seq[..=cut].to_vec();
                if fail == MapGpu {
                    exp.push(Forget);
                }
                if !matches!(fail, Lookup | Describe) {
                    exp.extend([Free, Destroy]);
                }
                let st = if fail == MapCpu {
                    NvStatus::INSUFFICIENT_RESOURCES
                } else {
                    TIMEOUT
                };
                assert_eq!(
                    (res, mem.calls, mem.recorded.is_some()),
                    (Err(st), exp, false)
                );
                owner.retire().unwrap();
                continue;
            }
            assert_eq!((res, &mem.calls[..]), (Ok(()), &seq[..]));
            assert_eq!(owner.retire(), Err(NvStatus::STATE_IN_USE));
            mem.calls.clear();
            assert_eq!(
                owner.allocate(&mut mem, Some(CHANNEL), CLASS, false),
                Ok(())
            );
            assert_eq!(mem.calls, [Lookup]);
            mem.calls.clear();
            mem.fail = Some(Detach);
            assert_eq!(owner.release(&mut mem, CHANNEL, false), Err(TIMEOUT));
            assert_eq!(
                (&mem.calls[..], mem.recorded.is_some()),
                (&[Lookup, Detach][..], true)
            );
            mem.calls.clear();
            mem.fail = None;
            assert_eq!(owner.release(&mut mem, CHANNEL, false), Ok(()));
            assert_eq!(
                (&mem.calls[..], mem.recorded.is_some()),
                (&[Lookup, Detach, Forget, Free, Destroy][..], false)
            );
            owner.retire().unwrap();
        }

        // Release on unrecorded channel is Ok(()); lookup error propagates; underflow & overflow refused.
        let mut owner = loaded_owner();
        let mut idle_mem = Memory::default();
        assert_eq!(owner.release(&mut idle_mem, CHANNEL, false), Ok(()));
        assert_eq!(idle_mem.calls, [Lookup]);
        idle_mem.calls.clear();
        idle_mem.fail = Some(Lookup);
        assert_eq!(owner.release(&mut idle_mem, CHANNEL, false), Err(TIMEOUT));
        let mut underflow = Memory {
            recorded: Some(RecordedContext {
                descriptor: DESCRIPTOR,
                owner_id: owner.owner_id(),
                load_generation: 1,
            }),
            reusable: true,
            ..Memory::default()
        };
        assert_eq!(
            owner.allocate(&mut underflow, Some(CHANNEL), CLASS, false),
            Err(INVALID_STATE)
        );
        underflow.calls.clear();
        assert_eq!(
            owner.release(&mut underflow, CHANNEL, false),
            Err(INVALID_STATE)
        );
        assert_eq!(
            (&underflow.calls[..], underflow.recorded.is_some()),
            (&[Lookup][..], true)
        );
        owner.active_contexts = u32::MAX;
        let mut ovf = Memory::default();
        assert_eq!(
            owner.allocate(&mut ovf, Some(CHANNEL), CLASS, false),
            Err(NvStatus::INSUFFICIENT_RESOURCES)
        );
        assert_eq!(ovf.calls, [Lookup]);

        // map_gpu error with retained_va pins active_contexts and rejects reuse until detached,
        // and blocks encoder retirement while live.
        let mut owner2 = loaded_owner();
        let ready = owner2.ready_media(CLASS).unwrap();
        assert_eq!(
            (
                ready.owner_id(),
                ready.descriptor(),
                ready.class(),
                ready.generation()
            ),
            (owner2.owner_id(), ENGINE, CLASS, 1)
        );
        let mut retained = Memory {
            fail: Some(MapGpu),
            retained_va_on_map_err: Some(0x10_0000),
            ..Memory::default()
        };
        {
            let mut media = owner2.media_contexts(ready).unwrap();
            assert!(media.is_idle());
            assert_eq!(
                media.allocate(&mut Memory::default(), CHANNEL, 0xc3b7),
                Err(INVALID_OBJECT)
            );
            assert_eq!(media.allocate(&mut retained, CHANNEL, CLASS), Err(TIMEOUT));
            assert!(!media.is_idle() && retained.recorded.is_some());
            assert_eq!(
                media.allocate(&mut retained, CHANNEL, CLASS),
                Err(INVALID_STATE)
            );
        }
        assert_eq!(owner2.retire(), Err(NvStatus::STATE_IN_USE));
        retained.fail = None;
        {
            let mut media = owner2.media_contexts(ready).unwrap();
            assert_eq!(media.release(&mut retained, CHANNEL), Ok(()));
            assert!(media.is_idle() && retained.recorded.is_none());
        }

        // Two sequential handles from a copied ready token share the single owner counter:
        // handle A allocates, handle B sees !is_idle, reuses, and releases cleanly.
        let (ready_a, ready_b) = (ready, ready);
        let mut shared_mem = Memory::default();
        {
            let mut media_a = owner2.media_contexts(ready_a).unwrap();
            assert_eq!(media_a.allocate(&mut shared_mem, CHANNEL, CLASS), Ok(()));
            assert!(!media_a.is_idle());
        }
        assert_eq!(owner2.retire(), Err(NvStatus::STATE_IN_USE));
        {
            let mut media_b = owner2.media_contexts(ready_b).unwrap();
            assert!(!media_b.is_idle());
            assert_eq!(media_b.allocate(&mut shared_mem, CHANNEL, CLASS), Ok(()));
            assert!(!media_b.is_idle());
            assert_eq!(media_b.release(&mut shared_mem, CHANNEL), Ok(()));
            assert!(media_b.is_idle() && shared_mem.recorded.is_none());
        }
        {
            let mut media_a = owner2.media_contexts(ready_a).unwrap();
            assert!(media_a.is_idle());
            assert_eq!(media_a.release(&mut shared_mem, CHANNEL), Ok(()));
        }

        // Retired encoder and reloaded encoder (new load_generation) reject stale tokens,
        // and another encoder instance rejects foreign tokens.
        owner2.retire().unwrap();
        assert_eq!(owner2.media_contexts(ready).err(), Some(INVALID_STATE));
        owner2
            .load_registered_classes([(CLASS, ENGINE)].into_iter(), &[], |c| {
                Some(std::vec![0u32; c])
            })
            .unwrap();
        assert_eq!(owner2.media_contexts(ready).err(), Some(INVALID_STATE));
        owner2.finish_load(|| Ok(())).unwrap();
        assert_eq!(owner2.media_contexts(ready).err(), Some(INVALID_STATE));
        let fresh = owner2.ready_media(CLASS).unwrap();
        assert_eq!(fresh.generation(), 2);
        assert!(owner2.media_contexts(fresh).is_ok());

        let mut other = Gp104EncoderOwner::<Vec<u32>>::new(0, 3).unwrap();
        other
            .load_registered_classes([(CLASS, other.engine_key())].into_iter(), &[], |c| {
                Some(std::vec![0u32; c])
            })
            .unwrap();
        other.finish_load(|| Ok(())).unwrap();
        assert_eq!(other.media_contexts(fresh).err(), Some(INVALID_STATE));

        // Same instance, class, and generation, but different context layout (selector 1 vs 3):
        // reject mismatched layout token while keeping copied tokens from the same owner valid.
        let mut sel1 = Gp104EncoderOwner::<Vec<u32>>::new(1, 1).unwrap();
        sel1.load_registered_classes([(CLASS, sel1.engine_key())].into_iter(), &[], |c| {
            Some(std::vec![0u32; c])
        })
        .unwrap();
        sel1.finish_load(|| Ok(())).unwrap();
        let tok_sel1 = sel1.ready_media(CLASS).unwrap();
        let mut sel3 = Gp104EncoderOwner::<Vec<u32>>::new(1, 3).unwrap();
        sel3.load_registered_classes([(CLASS, sel3.engine_key())].into_iter(), &[], |c| {
            Some(std::vec![0u32; c])
        })
        .unwrap();
        sel3.finish_load(|| Ok(())).unwrap();
        assert_eq!(tok_sel1.generation(), 1);
        assert_eq!(sel3.media_contexts(tok_sel1).err(), Some(INVALID_STATE));
        let tok_sel1_copy = tok_sel1;
        assert!(sel1.media_contexts(tok_sel1_copy).is_ok());
    }

    #[derive(Default)]
    struct SharedMemory {
        next_desc: u32,
        entries: Vec<(u32, u32, RecordedContext<u32>, bool)>,
        detached: Vec<(u32, u32)>,
        freed: Vec<u32>,
    }

    impl Gp104VideoContextMemory for SharedMemory {
        type Channel = u32;
        type Descriptor = u32;

        fn lookup(&mut self, ch: u32, eng: u32) -> Result<Option<RecordedContext<u32>>, NvStatus> {
            Ok(self
                .entries
                .iter()
                .find(|(c, e, _, _)| *c == ch && *e == eng)
                .map(|(_, _, rec, _)| *rec))
        }
        fn describe(&mut self, _: u32, _: u32, _: u32) -> Result<u32, NvStatus> {
            self.next_desc += 1;
            Ok(100 + self.next_desc)
        }
        fn attach_gpu(&mut self, _: u32) -> Result<(), NvStatus> {
            Ok(())
        }
        fn allocate(&mut self, _: u32, _: &[ContextAperture]) -> Result<(), NvStatus> {
            Ok(())
        }
        fn clear_cpu(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
            Ok(())
        }
        fn record(
            &mut self,
            ch: u32,
            eng: u32,
            record: RecordedContext<u32>,
        ) -> Result<(), NvStatus> {
            self.entries.push((ch, eng, record, false));
            Ok(())
        }
        fn reusable(&mut self, desc: u32) -> bool {
            self.entries
                .iter()
                .any(|(_, _, rec, ok)| rec.descriptor == desc && *ok)
        }
        fn map_gpu(&mut self, ch: u32, eng: u32) -> Result<(), ContextMapError> {
            if let Some(entry) = self
                .entries
                .iter_mut()
                .find(|(c, e, _, _)| *c == ch && *e == eng)
            {
                entry.3 = true;
            }
            Ok(())
        }
        fn detach(&mut self, ch: u32, eng: u32) -> Result<(), NvStatus> {
            self.detached.push((ch, eng));
            Ok(())
        }
        fn forget(&mut self, ch: u32, eng: u32) {
            self.entries.retain(|(c, e, _, _)| !(*c == ch && *e == eng));
        }
        fn free(&mut self, desc: u32) {
            self.freed.push(desc);
        }
        fn destroy(&mut self, _: u32) {}
    }

    #[test]
    fn gp104_owner_lifetime_binding_and_shared_memory_accounting() {
        const CH_A: u32 = 17;
        const CH_B: u32 = 23;

        // 1. Two independently constructed owners with identical (instance, selector, class, gen)
        //    get distinct owner IDs and reject each other's Gp104ReadyMedia tokens.
        let mut owner_a = loaded_owner();
        let mut owner_b = loaded_owner();
        assert_ne!(owner_a.owner_id(), owner_b.owner_id());
        let tok_a = owner_a.ready_media(CLASS).unwrap();
        let tok_b = owner_b.ready_media(CLASS).unwrap();
        assert_eq!(tok_a.generation(), 1);
        assert_eq!(tok_b.generation(), 1);
        assert_eq!(owner_b.media_contexts(tok_a).err(), Some(INVALID_STATE));
        assert_eq!(owner_a.media_contexts(tok_b).err(), Some(INVALID_STATE));

        // 2. Reconstructed owner (load_generation restarts 0 -> 1) rejects token from dropped owner.
        let dropped_tok = {
            let ephemeral = loaded_owner();
            ephemeral.ready_media(CLASS).unwrap()
        };
        let mut reconstructed = loaded_owner();
        assert_ne!(reconstructed.owner_id(), dropped_tok.owner_id());
        assert_eq!(
            reconstructed.media_contexts(dropped_tok).err(),
            Some(INVALID_STATE)
        );

        // 3. Shared memory backend: owner B cannot reuse or release owner A's descriptor.
        let mut shared = SharedMemory::default();
        assert_eq!(
            owner_a.allocate(&mut shared, Some(CH_A), CLASS, false),
            Ok(())
        );
        assert_eq!(owner_a.retire(), Err(NvStatus::STATE_IN_USE));

        assert_eq!(
            owner_b.allocate(&mut shared, Some(CH_A), CLASS, false),
            Err(INVALID_STATE)
        );
        {
            let mut media_b = owner_b.media_contexts(tok_b).unwrap();
            assert!(media_b.is_idle());
            assert_eq!(
                media_b.allocate(&mut shared, CH_A, CLASS),
                Err(INVALID_STATE)
            );
            assert!(media_b.is_idle());
            assert_eq!(media_b.release(&mut shared, CH_A), Err(INVALID_STATE));
        }
        assert!(shared.detached.is_empty() && shared.freed.is_empty());

        // 4. Even when owner B owns another active context (CH_B), it cannot release owner A's
        //    CH_A descriptor or corrupt its own active_contexts accounting.
        assert_eq!(
            owner_b.allocate(&mut shared, Some(CH_B), CLASS, false),
            Ok(())
        );
        assert_eq!(owner_b.retire(), Err(NvStatus::STATE_IN_USE));
        assert_eq!(
            owner_b.release(&mut shared, CH_A, false),
            Err(INVALID_STATE)
        );
        {
            let mut media_b = owner_b.media_contexts(tok_b).unwrap();
            assert!(!media_b.is_idle());
            assert_eq!(media_b.release(&mut shared, CH_A), Err(INVALID_STATE));
            assert!(!media_b.is_idle());
        }
        assert!(shared.detached.is_empty() && shared.freed.is_empty());
        assert_eq!(owner_b.retire(), Err(NvStatus::STATE_IN_USE));

        // Each owner cleanly releases only its own context and can then retire.
        assert_eq!(owner_b.release(&mut shared, CH_B, false), Ok(()));
        owner_b.retire().unwrap();
        assert_eq!(owner_a.release(&mut shared, CH_A, false), Ok(()));
        owner_a.retire().unwrap();
        assert!(shared.entries.is_empty());

        // 5. A stale-generation record belonging to the same owner_id is rejected even while
        //    that owner has another live context in its newer generation.
        owner_a
            .load_registered_classes([(CLASS, ENGINE)].into_iter(), &[], |c| {
                Some(std::vec![0u32; c])
            })
            .unwrap();
        owner_a.finish_load(|| Ok(())).unwrap();
        assert_eq!(
            owner_a.allocate(&mut shared, Some(CH_B), CLASS, false),
            Ok(())
        );
        shared.entries.push((
            CH_A,
            ENGINE,
            RecordedContext {
                descriptor: 999,
                owner_id: owner_a.owner_id(),
                load_generation: 1,
            },
            true,
        ));
        assert_eq!(
            owner_a.allocate(&mut shared, Some(CH_A), CLASS, false),
            Err(INVALID_STATE)
        );
        assert_eq!(
            owner_a.release(&mut shared, CH_A, false),
            Err(INVALID_STATE)
        );
        assert_eq!(owner_a.retire(), Err(NvStatus::STATE_IN_USE));
        assert_eq!(owner_a.release(&mut shared, CH_B, false), Ok(()));
        owner_a.retire().unwrap();
    }
}
