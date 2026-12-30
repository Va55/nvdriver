//! Exact580 root-level migration range and channel-update sequencing.
//! Physical instance-block writes remain mandatory backend operations.
use nv_rs_abi::NvStatus;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidRange,
    InvalidSize,
    Backend(NvStatus),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryRange {
    pub first: u32,
    pub last: u32,
}
impl EntryRange {
    fn intersection(self, other: Self) -> Option<Self> {
        let first = self.first.max(other.first);
        let last = self.last.min(other.last);
        (first <= last).then_some(Self { first, last })
    }
}
/// mmuWalkModifyLevelInstance copy/fill ranges after shared-management callbacks
/// clip them to RM-internal entries. External entries must remain untouched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootCopyPlan {
    copy: Option<EntryRange>,
    invalidate: Option<EntryRange>,
    old_entries: u32,
    new_entries: u32,
}
impl RootCopyPlan {
    pub fn copy_range(&self) -> Option<EntryRange> {
        self.copy
    }
    pub fn invalidate_range(&self) -> Option<EntryRange> {
        self.invalidate
    }
    pub fn new(old_entries: u32, new_entries: u32, internal: EntryRange) -> Result<Self, Error> {
        if old_entries == 0 || new_entries == 0 {
            return Err(Error::InvalidSize);
        }
        if internal.first > internal.last {
            return Err(Error::InvalidRange);
        }
        let copy = EntryRange {
            first: 0,
            last: old_entries.min(new_entries) - 1,
        }
        .intersection(internal);
        let invalidate = if new_entries > old_entries {
            EntryRange {
                first: old_entries,
                last: new_entries - 1,
            }
            .intersection(internal)
        } else {
            None
        };
        Ok(Self {
            copy,
            invalidate,
            old_entries,
            new_entries,
        })
    }
    /// CPU-only initialization of unpublished roots. The caller supplies the
    /// format's invalid entry; this routine does not infer architecture state.
    pub fn apply_unpublished(
        &self,
        old: &[u64],
        new: &mut [u64],
        invalid_entry: u64,
    ) -> Result<(), Error> {
        if old.len() != self.old_entries as usize || new.len() != self.new_entries as usize {
            return Err(Error::InvalidSize);
        }
        if let Some(range) = self.copy {
            let first = range.first as usize;
            let end = range.last as usize + 1;
            crate::le::idx::copy_slice(&mut new[first..end], &old[first..end]);
        }
        if let Some(range) = self.invalidate {
            for slot in &mut new[range.first as usize..range.last as usize + 1] {
                *slot = invalid_entry;
            }
        }
        Ok(())
    }
}
/// Exact _nv013511rm VASpace-flag dispatch before GPU-mode predicates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PdbRoute {
    StaticBar1OrHda,
    Pmu,
    Perfmon,
    ChannelOrDelegated,
}
pub const fn pdb_route(vaspace_flags: u32) -> PdbRoute {
    if vaspace_flags & 0x0080_0080 != 0 {
        PdbRoute::StaticBar1OrHda
    } else if vaspace_flags & 0x800 != 0 {
        PdbRoute::Pmu
    } else if vaspace_flags & 0x400 != 0 {
        PdbRoute::Perfmon
    } else {
        PdbRoute::ChannelOrDelegated
    }
}
/// A channel identity is supplied by the backend's owned FIFO enumeration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Channel {
    pub handle: u64,
    pub vaspace: u64,
    pub channel_id: u32,
    pub has_instance: bool,
}
/// _nv027751rm physical-channel loop. All methods are required; no stub provider
/// is supplied. validate_update_context must validate the original GPU/lock prerequisites without acquiring an unbalanced lock.
/// Backend methods must retain resources on partial failure and must never treat
/// missing hardware implementations as successful completion.
pub trait ChannelPdbBackend {
    fn validate_update_context(&mut self) -> Result<(), NvStatus>;
    fn next_channel(&mut self) -> Result<Option<Channel>, NvStatus>;
    fn missing_instance(&mut self, channel: Channel);
    fn channel_busy(&mut self, channel: Channel, mode: u32, check: bool) -> Result<bool, NvStatus>;
    fn refresh_vaspace(&mut self, vaspace: u64) -> Result<(), NvStatus>;
    fn commit_pdb_backing(&mut self, channel: Channel) -> Result<(), NvStatus>;
    fn commit_fifo_state(&mut self, channel: Channel) -> Result<(), NvStatus>;
}
/// Number of channel commits already applied is retained on failure. This is not
/// atomic rollback and does not prove any GPU TLB operation has completed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpdateFailure {
    pub status: NvStatus,
    pub committed: u32,
    pub failed_channel: Option<u64>,
    pub pdb_backing_may_have_changed: bool,
}
pub fn update_channel_pdbs<B: ChannelPdbBackend>(
    backend: &mut B,
    vaspace: u64,
    channel_id: Option<u32>,
    ignore_busy: bool,
) -> Result<u32, UpdateFailure> {
    let mut committed = 0u32;
    let mut failed_channel = None;
    let mut pdb_backing_may_have_changed = false;
    let mut run = || -> Result<(), NvStatus> {
        backend.validate_update_context()?;
        while let Some(channel) = backend.next_channel()? {
            if channel.vaspace != vaspace || channel_id.is_some_and(|id| id != channel.channel_id) {
                continue;
            }
            if !channel.has_instance {
                backend.missing_instance(channel);
                continue;
            }
            failed_channel = Some(channel.handle);
            let busy = backend.channel_busy(channel, 2, true)?;
            if busy && !ignore_busy {
                return Err(NvStatus(99));
            }
            backend.refresh_vaspace(vaspace)?;
            pdb_backing_may_have_changed = true;
            backend.commit_pdb_backing(channel)?;
            backend.commit_fifo_state(channel)?;
            committed = committed.checked_add(1).ok_or(NvStatus(0x1f))?;
            failed_channel = None;
            pdb_backing_may_have_changed = false;
        }
        Ok(())
    };
    match run() {
        Ok(()) => Ok(committed),
        Err(status) => Err(UpdateFailure {
            status,
            committed,
            failed_channel,
            pdb_backing_may_have_changed,
        }),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    mod oracle {
        include!("root_migration_oracle_vectors.rs");
    }
    #[test]
    fn original_c_shared_management_vectors() {
        for &(old_count, new_count, first, last, expected) in oracle::VECTORS {
            let old = [11, 12, 13, 14];
            let mut new = [99; 4];
            RootCopyPlan::new(old_count, new_count, EntryRange { first, last })
                .unwrap()
                .apply_unpublished(
                    &old[..old_count as usize],
                    &mut new[..new_count as usize],
                    0x40,
                )
                .unwrap();
            assert_eq!(&new[..new_count as usize], expected);
        }
    }
    #[test]
    fn original_callback_flags_preserve_branch_priority() {
        assert_eq!(pdb_route(0), PdbRoute::ChannelOrDelegated);
        assert_eq!(pdb_route(0x400), PdbRoute::Perfmon);
        assert_eq!(pdb_route(0xc00), PdbRoute::Pmu);
        assert_eq!(pdb_route(0xc80), PdbRoute::StaticBar1OrHda);
        assert_eq!(pdb_route(0x800000), PdbRoute::StaticBar1OrHda);
        assert_eq!(pdb_route(0x1000000), PdbRoute::ChannelOrDelegated);
    }
    #[test]
    fn external_entries_remain_untouched_in_growth_and_shrink() {
        let old = [11, 12, 13, 14];
        let mut new = [99; 8];
        RootCopyPlan::new(4, 8, EntryRange { first: 2, last: 5 })
            .unwrap()
            .apply_unpublished(&old, &mut new, 0x40)
            .unwrap();
        assert_eq!(new, [99, 99, 13, 14, 0x40, 0x40, 99, 99]);
        let mut shrink = [99; 2];
        RootCopyPlan::new(4, 2, EntryRange { first: 1, last: 3 })
            .unwrap()
            .apply_unpublished(&old, &mut shrink, 0)
            .unwrap();
        assert_eq!(shrink, [99, 12]);
        let before = new;
        assert_eq!(
            RootCopyPlan::new(4, 8, EntryRange { first: 0, last: 7 })
                .unwrap()
                .apply_unpublished(&old[..3], &mut new, 0),
            Err(Error::InvalidSize)
        );
        assert_eq!(new, before);
    }
    struct Backend {
        cursor: usize,
        rows: [Channel; 3],
        calls: [u32; 12],
        count: usize,
        busy: bool,
        fail: u32,
    }
    impl Backend {
        fn record(&mut self, x: u32) -> Result<(), NvStatus> {
            self.calls[self.count] = x;
            self.count += 1;
            if self.fail == x {
                Err(NvStatus(0x55))
            } else {
                Ok(())
            }
        }
    }
    impl ChannelPdbBackend for Backend {
        fn validate_update_context(&mut self) -> Result<(), NvStatus> {
            self.record(1)
        }
        fn next_channel(&mut self) -> Result<Option<Channel>, NvStatus> {
            let r = self.rows.get(self.cursor).copied();
            self.cursor += 1;
            Ok(r)
        }
        fn missing_instance(&mut self, _: Channel) {
            self.record(9).unwrap();
        }
        fn channel_busy(&mut self, _: Channel, mode: u32, check: bool) -> Result<bool, NvStatus> {
            assert_eq!((mode, check), (2, true));
            self.record(2)?;
            Ok(self.busy)
        }
        fn refresh_vaspace(&mut self, _: u64) -> Result<(), NvStatus> {
            self.record(3)
        }
        fn commit_pdb_backing(&mut self, _: Channel) -> Result<(), NvStatus> {
            self.record(4)
        }
        fn commit_fifo_state(&mut self, channel: Channel) -> Result<(), NvStatus> {
            self.record(5)?;
            if channel.handle == 2 {
                Err(NvStatus(0x66))
            } else {
                Ok(())
            }
        }
    }
    fn backend() -> Backend {
        let c = Channel {
            handle: 1,
            vaspace: 7,
            channel_id: 3,
            has_instance: true,
        };
        Backend {
            cursor: 0,
            rows: [
                Channel { vaspace: 8, ..c },
                c,
                Channel {
                    has_instance: false,
                    ..c
                },
            ],
            calls: [0; 12],
            count: 0,
            busy: false,
            fail: 0,
        }
    }
    #[test]
    fn exact_channel_filter_busy_and_commit_order() {
        let mut b = backend();
        assert_eq!(update_channel_pdbs(&mut b, 7, Some(3), false), Ok(1));
        assert_eq!(&b.calls[..b.count], &[1, 2, 3, 4, 5, 9]);
        let mut b = backend();
        b.busy = true;
        assert_eq!(
            update_channel_pdbs(&mut b, 7, None, false),
            Err(UpdateFailure {
                status: NvStatus(99),
                committed: 0,
                failed_channel: Some(1),
                pdb_backing_may_have_changed: false
            })
        );
        assert_eq!(&b.calls[..b.count], &[1, 2]);
        let mut b = backend();
        b.busy = true;
        assert_eq!(update_channel_pdbs(&mut b, 7, None, true), Ok(1));
    }
    #[test]
    fn every_backend_failure_stops_and_partial_commit_is_retained() {
        for stage in 1..=5 {
            let mut b = backend();
            b.fail = stage;
            let e = update_channel_pdbs(&mut b, 7, None, false).unwrap_err();
            assert_eq!(
                e,
                UpdateFailure {
                    status: NvStatus(0x55),
                    committed: 0,
                    failed_channel: if stage == 1 { None } else { Some(1) },
                    pdb_backing_may_have_changed: stage >= 4
                }
            );
            assert_eq!(b.calls[b.count - 1], stage);
        }
        let mut b = backend();
        b.rows[2] = Channel {
            handle: 2,
            ..b.rows[1]
        };
        assert_eq!(
            update_channel_pdbs(&mut b, 7, None, false),
            Err(UpdateFailure {
                status: NvStatus(0x66),
                committed: 1,
                failed_channel: Some(2),
                pdb_backing_may_have_changed: true
            })
        );
        assert_eq!(&b.calls[..b.count], &[1, 2, 3, 4, 5, 2, 3, 4, 5]);
        let mut b = backend();
        assert_eq!(update_channel_pdbs(&mut b, 7, Some(999), false), Ok(0));
        assert_eq!(b.count, 1);
    }
}
