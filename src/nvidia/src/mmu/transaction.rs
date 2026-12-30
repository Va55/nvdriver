//! Serialized leaf replacement with completion-aware publication and recovery.
//! The caller must hold its page-tree/address-space lock for every operation.
//! Physical backing stays pinned until commit or successful recovery completes.
use super::{Error, LeafWriter, PageWrite};

/// A real implementation must order all earlier CPU table stores before invalidate
/// and wait for completion of every earlier submitted invalidate. An error may
/// leave work in flight. `quiesce` must stop address-space users and drain earlier
/// work even if submission returned an error; it is required before restoration.
pub trait Publication {
    /// Wait for the previous page-tree tracker and order prior accesses to pages
    /// before enabling their new mappings. Must run before the first table store.
    fn prepare_update(&mut self) -> Result<(), Error>;
    fn publish_cpu_writes(&mut self) -> Result<(), Error>;
    fn invalidate(&mut self, start: u64, bytes: u64, page: u64) -> Result<(), Error>;
    fn wait_complete(&mut self) -> Result<(), Error>;
    fn quiesce(&mut self) -> Result<(), Error>;
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Ready,
    RecoveryRequired,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionError {
    InvalidPlan,
    Capacity,
    RecoveryRequired,
    Backend(Error),
}

pub struct MappingTransaction<const N: usize> {
    state: State,
    count: usize,
    page: u64,
    plan: [PageWrite; N],
    changed: [bool; N],
}
impl<const N: usize> Default for MappingTransaction<N> {
    fn default() -> Self {
        Self::new()
    }
}
impl<const N: usize> MappingTransaction<N> {
    pub const fn new() -> Self {
        Self {
            state: State::Ready,
            count: 0,
            page: 0,
            plan: [PageWrite {
                va: 0,
                old: 0,
                new: 0,
            }; N],
            changed: [false; N],
        }
    }
    pub const fn state(&self) -> State {
        self.state
    }
    pub fn commit<W: LeafWriter, P: Publication>(
        &mut self,
        writer: &mut W,
        publisher: &mut P,
        plan: &[PageWrite],
        page: u64,
    ) -> Result<(), TransactionError> {
        if self.state != State::Ready {
            return Err(TransactionError::RecoveryRequired);
        }
        if plan.len() > N {
            return Err(TransactionError::Capacity);
        }
        if plan.is_empty() || !page.is_power_of_two() || page < 4096 {
            return Err(TransactionError::InvalidPlan);
        }
        let bytes = page
            .checked_mul(plan.len() as u64)
            .ok_or(TransactionError::InvalidPlan)?;
        plan[0]
            .va
            .checked_add(bytes)
            .ok_or(TransactionError::InvalidPlan)?;
        for (i, p) in plan.iter().enumerate() {
            if p.va != plan[0].va + page * i as u64 || p.va & (page - 1) != 0 {
                return Err(TransactionError::InvalidPlan);
            }
        }
        publisher
            .prepare_update()
            .map_err(TransactionError::Backend)?;
        crate::le::idx::copy_slice(&mut self.plan[..plan.len()], plan);
        self.count = plan.len();
        self.page = page;
        super::fill_slice(&mut self.changed, false);
        for (i, p) in plan.iter().enumerate() {
            match writer.replace(p.va, p.old, p.new) {
                Ok(()) => self.changed[i] = true,
                Err(e) => {
                    // Some earlier stores may already be visible to GPU walkers.
                    // Never claim atomic rollback without draining GPU activity.
                    self.state = if i == 0 {
                        State::Ready
                    } else {
                        State::RecoveryRequired
                    };
                    return Err(TransactionError::Backend(e));
                }
            }
        }
        self.state = State::RecoveryRequired;
        publisher
            .publish_cpu_writes()
            .and_then(|()| publisher.invalidate(plan[0].va, bytes, page))
            .and_then(|()| publisher.wait_complete())
            .map_err(TransactionError::Backend)?;
        super::fill_slice(&mut self.changed, false);
        self.count = 0;
        self.state = State::Ready;
        Ok(())
    }
    /// Requires backend quiescence before rollback. If rollback or its visibility
    /// completion fails, backing remains pinned and new transactions stay blocked.
    /// Retrying recovery is supported; successful restores are tracked individually.
    pub fn recover<W: LeafWriter, P: Publication>(
        &mut self,
        writer: &mut W,
        publisher: &mut P,
    ) -> Result<(), TransactionError> {
        if self.state == State::Ready {
            return Ok(());
        }
        publisher.quiesce().map_err(TransactionError::Backend)?;
        for i in (0..self.count).rev() {
            if self.changed[i] {
                let p = self.plan[i];
                writer
                    .replace(p.va, p.new, p.old)
                    .map_err(TransactionError::Backend)?;
                self.changed[i] = false;
            }
        }
        publisher
            .publish_cpu_writes()
            .and_then(|()| {
                publisher.invalidate(self.plan[0].va, self.page * self.count as u64, self.page)
            })
            .and_then(|()| publisher.wait_complete())
            .map_err(TransactionError::Backend)?;
        self.count = 0;
        self.state = State::Ready;
        Ok(())
    }
}

/// OS/DMA allocations must carry both device-visible address and CPU mapping
/// token. Coherence is an allocation property, not inferred from address bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmaAllocation {
    pub device_address: u64,
    pub bytes: u64,
    pub alignment: u64,
    pub coherent: bool,
    pub token: u64,
}
impl DmaAllocation {
    /// Validate the encoded backing range against the negotiated Linux DMA mask.
    /// This does not establish allocation ownership; the adapter validates token.
    pub fn validate(&self, dma_bits: u8) -> Result<(), Error> {
        if self.bytes == 0 || self.token == 0 {
            return Err(Error::InvalidRange);
        }
        if !self.alignment.is_power_of_two()
            || self.alignment < 4096
            || self.device_address & (self.alignment - 1) != 0
        {
            return Err(Error::Alignment);
        }
        if dma_bits == 0 || dma_bits > 64 {
            return Err(Error::AddressWidth);
        }
        let end = self
            .device_address
            .checked_add(self.bytes - 1)
            .ok_or(Error::Overflow)?;
        if dma_bits < 64 && end >= (1u64 << dma_bits) {
            return Err(Error::AddressWidth);
        }
        Ok(())
    }
    pub fn validate_slice(&self, offset: u64, bytes: u64) -> Result<(), Error> {
        if bytes == 0 || offset.checked_add(bytes).ok_or(Error::Overflow)? > self.bytes {
            return Err(Error::InvalidRange);
        }
        Ok(())
    }
}
/// Implemented by Linux DMA adapter. Tokens are adapter-owned, generation checked;
/// freeing requires that no GPU mappings or in-flight commands reference backing.
/// A DMA mask narrower than the PTE field must be enforced by the adapter.
pub trait DmaAllocator {
    fn allocate(&mut self, bytes: u64, alignment: u64) -> Result<DmaAllocation, Error>;
    fn sync_for_device(
        &mut self,
        allocation: &DmaAllocation,
        offset: u64,
        bytes: u64,
    ) -> Result<(), Error>;
    fn sync_for_cpu(
        &mut self,
        allocation: &DmaAllocation,
        offset: u64,
        bytes: u64,
    ) -> Result<(), Error>;
    fn release(&mut self, allocation: DmaAllocation) -> Result<(), Error>;
}
#[cfg(test)]
mod tests {
    use super::*;
    struct Backend {
        entries: [u64; 3],
        calls: usize,
        fail_write: usize,
        log: [u8; 32],
        n: usize,
        fail_stage: u8,
    }
    impl Backend {
        fn new() -> Self {
            Self {
                entries: [0; 3],
                calls: 0,
                fail_write: usize::MAX,
                log: [0; 32],
                n: 0,
                fail_stage: 0,
            }
        }
        fn step(&mut self, s: u8) -> Result<(), Error> {
            self.log[self.n] = s;
            self.n += 1;
            if self.fail_stage == s {
                Err(Error::TableRead)
            } else {
                Ok(())
            }
        }
    }
    impl LeafWriter for Backend {
        fn replace(&mut self, va: u64, old: u64, new: u64) -> Result<(), Error> {
            self.calls += 1;
            if self.calls == self.fail_write {
                return Err(Error::TableRead);
            }
            let e = &mut self.entries[(va / 4096) as usize];
            if *e != old {
                return Err(Error::Conflict);
            }
            *e = new;
            Ok(())
        }
    }
    impl Publication for Backend {
        fn prepare_update(&mut self) -> Result<(), Error> {
            self.step(5)
        }
        fn publish_cpu_writes(&mut self) -> Result<(), Error> {
            self.step(1)
        }
        fn invalidate(&mut self, _: u64, _: u64, _: u64) -> Result<(), Error> {
            self.step(2)
        }
        fn wait_complete(&mut self) -> Result<(), Error> {
            self.step(3)
        }
        fn quiesce(&mut self) -> Result<(), Error> {
            self.step(4)
        }
    }
    fn plan() -> [PageWrite; 3] {
        [
            PageWrite {
                va: 0,
                old: 0,
                new: 11,
            },
            PageWrite {
                va: 4096,
                old: 0,
                new: 22,
            },
            PageWrite {
                va: 8192,
                old: 0,
                new: 33,
            },
        ]
    }
    #[test]
    fn successful_commit_orders_visibility_and_completion() {
        let (mut w, mut p) = (Backend::new(), Backend::new());
        let mut tx = MappingTransaction::<3>::new();
        tx.commit(&mut w, &mut p, &plan(), 4096).unwrap();
        assert_eq!(p.log[..p.n], [5, 1, 2, 3]);
        assert_eq!(w.entries, [11, 22, 33]);
        assert_eq!(tx.state(), State::Ready);
    }
    #[test]
    fn failure_at_each_publication_stage_blocks_new_updates() {
        for stage in 1..=3 {
            let (mut w, mut p) = (Backend::new(), Backend::new());
            p.fail_stage = stage;
            let mut tx = MappingTransaction::<3>::new();
            assert!(tx.commit(&mut w, &mut p, &plan(), 4096).is_err());
            assert_eq!(tx.state(), State::RecoveryRequired);
            assert_eq!(
                tx.commit(&mut w, &mut p, &plan(), 4096),
                Err(TransactionError::RecoveryRequired)
            );
            p.fail_stage = 0;
            tx.recover(&mut w, &mut p).unwrap();
            assert_eq!(w.entries, [0; 3]);
            assert_eq!(tx.state(), State::Ready);
            assert_eq!(&p.log[p.n - 4..p.n], &[4, 1, 2, 3]);
        }
    }
    #[test]
    fn partial_write_and_recovery_failure_remain_pinned() {
        let (mut w, mut p) = (Backend::new(), Backend::new());
        w.fail_write = 3;
        let mut tx = MappingTransaction::<3>::new();
        assert!(tx.commit(&mut w, &mut p, &plan(), 4096).is_err());
        assert_eq!(w.entries, [11, 22, 0]);
        p.fail_stage = 4;
        assert!(tx.recover(&mut w, &mut p).is_err());
        assert_eq!(w.entries, [11, 22, 0]);
        p.fail_stage = 0;
        w.fail_write = 5;
        assert!(tx.recover(&mut w, &mut p).is_err());
        assert_eq!(tx.state(), State::RecoveryRequired);
        assert_eq!(w.entries, [11, 0, 0]);
        w.fail_write = usize::MAX;
        tx.recover(&mut w, &mut p).unwrap();
        assert_eq!(w.entries, [0; 3]);
    }
    #[test]
    fn malformed_plan_never_writes() {
        let (mut w, mut p) = (Backend::new(), Backend::new());
        let mut tx = MappingTransaction::<3>::new();
        let mut x = plan();
        x[1].va = 0;
        assert_eq!(
            tx.commit(&mut w, &mut p, &x, 4096),
            Err(TransactionError::InvalidPlan)
        );
        assert_eq!(w.calls, 0);
        assert_eq!(p.n, 0);
    }
    #[test]
    fn first_write_failure_is_unpublished_and_reusable() {
        let (mut w, mut p) = (Backend::new(), Backend::new());
        w.fail_write = 1;
        let mut tx = MappingTransaction::<3>::new();
        assert!(tx.commit(&mut w, &mut p, &plan(), 4096).is_err());
        assert_eq!(tx.state(), State::Ready);
        assert_eq!(&p.log[..p.n], &[5]);
        w.fail_write = usize::MAX;
        tx.commit(&mut w, &mut p, &plan(), 4096).unwrap();
    }
    #[test]
    fn preparation_failure_precedes_any_page_store() {
        let (mut w, mut p) = (Backend::new(), Backend::new());
        p.fail_stage = 5;
        let mut tx = MappingTransaction::<3>::new();
        assert!(tx.commit(&mut w, &mut p, &plan(), 4096).is_err());
        assert_eq!(w.calls, 0);
        assert_eq!(tx.state(), State::Ready);
    }
    #[test]
    fn dma_ranges_use_actual_mask_not_pte_encoding_capacity() {
        let a = DmaAllocation {
            device_address: (1 << 40) - 4096,
            bytes: 4096,
            alignment: 4096,
            coherent: true,
            token: 1,
        };
        assert_eq!(a.validate(40), Ok(()));
        assert_eq!(
            DmaAllocation { bytes: 4097, ..a }.validate(40),
            Err(Error::AddressWidth)
        );
        assert_eq!(a.validate_slice(4095, 1), Ok(()));
        assert_eq!(a.validate_slice(4095, 2), Err(Error::InvalidRange));
        assert_eq!(a.validate_slice(u64::MAX, 2), Err(Error::Overflow));
        assert_eq!(
            DmaAllocation { token: 0, ..a }.validate(40),
            Err(Error::InvalidRange)
        );
    }
}
