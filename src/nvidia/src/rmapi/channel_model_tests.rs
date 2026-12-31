//! A model test of the channel lifecycle: schedule, stop, recovery and reap.
//!
//! It runs every sequence of a few operations on one channel group, from several start states, and
//! makes the engine steps of each operation fail in turn, up to two in a sequence. [`Hw`] is the
//! state of the hardware as far as the driver can know it. The invariants are checked against that
//! state, not against the record in [`Table`], and come from the comments in `channel.rs` and from
//! `docs/STOCK_DIVERGENCES.md` (SD-103).
//!
//! The search is breadth first and visits each state once, so a violation is printed with a
//! shortest sequence.
use super::*;
use crate::rmapi::channel::{
    Channel, ChannelRequest, Group, GroupRequest, IsolationId, Share, UserdFileOwner,
};
use crate::rmapi::slab::{DynVec, Slab};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;
use std::hash::{BuildHasherDefault, Hasher};

const CLIENT: u32 = 1;
const SPACE_7: u32 = 7;
/// The group under test, and one running group on each of the two runlists.
const GROUP: u32 = 0x10;
const OTHERS: [u32; 2] = [0x20, 0x30];
const MEMBERS: usize = 3;
/// Records of the group under test, with the freed ones that still retire.
const RECORDS: usize = 4;
/// The runlists by index: graphics and one copy engine.
const RUNLISTS: [u32; 2] = [0, 2];
const ENGINES: [u32; 2] = [channel::ENGINE_GR0, channel::ENGINE_COPY0 + 2];
const TIMEOUT: NvStatus = NvStatus(0x65);
const PLAIN: [u8; 3] = [1, 0, 0];
const FORMS: [[u8; 3]; 5] = [PLAIN, [1, 0, 1], [1, 1, 0], [1, 1, 1], [0, 0, 0]];

/// A set of channel ids.
type Set = u16;

fn bit(id: u32) -> Set {
    1 << id
}

fn runlist_index(runlist: u32) -> usize {
    RUNLISTS.iter().position(|rl| *rl == runlist).unwrap()
}

/// What the driver can know about the hardware, and what the operations asked for so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
struct Hw {
    allocated: Set,
    bound: Set,
    enabled: Set,
    /// The last confirmed image of each runlist.
    confirmed: [Set; 2],
    /// That image and each later one whose submission failed. The hardware can have taken such an
    /// image or not. The engine answers the same in both cases, so one run covers both.
    possible: [Set; 2],
    /// Channels that the host could load since the last confirmed preempt of their group. A preempt
    /// takes a channel out only when it can't be loaded again: disabled, unbound or not listed.
    loaded: Set,
    /// Members of the group under test. All others are in a group of their own.
    ours: Set,
    gr_reset: bool,

    /// Allocated with flags bit 6, and no start by their own schedule was tried yet.
    waiting: Set,
    context_bound: Set,
    /// A schedule started them, and nothing switched them off since.
    on: Set,
    stopped: Set,
    /// EVICT_CTX cleared `bound` in their records, but they are bound.
    evicted: Set,
    /// A recovery did not switch them off and take them out of the hardware for certain, and
    /// nothing did since.
    unrecovered: Set,
    /// Not in the hardware, but the recovery could not switch them off. Their record can keep the
    /// mark until they are freed or recovered again.
    left_on: Set,
    /// The submission of a schedule of the whole group was not confirmed. The next schedule
    /// completes it (SD-103), for these members too.
    open: bool,
    unfinished: Set,
    /// Enabled by a schedule that then submitted the runlist. A retry does not enable them again.
    staged: Set,
    /// EVICT_CTX could not switch them off, and answered so.
    refused: Set,
}

impl Hw {
    fn listed(&self) -> Set {
        self.possible[0] | self.possible[1]
    }
    fn loadable(&self) -> Set {
        self.bound & self.enabled & self.listed()
    }
    /// Channels whose instance the hardware can still use.
    fn in_use(&self) -> Set {
        self.bound | self.listed() | self.loaded
    }
    fn running(&self) -> Set {
        self.bound & self.enabled & (self.confirmed[0] | self.confirmed[1])
    }
    /// A member of the group under test is scheduled.
    fn group_runs(&self) -> bool {
        self.ours & self.bound & (self.confirmed[0] | self.confirmed[1]) != 0
    }
    fn group_of(&self, id: u32) -> Set {
        if self.ours & bit(id) != 0 {
            self.ours
        } else {
            bit(id)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Op {
    Alloc { delayed: bool },
    BindContext(usize),
    BindEngine(usize, usize),
    ScheduleGroup([u8; 3]),
    ScheduleChannel(usize, [u8; 3]),
    Stop(usize),
    Free(usize),
    Evict(usize),
    Recover,
    ScheduleOther(usize),
    SetTimeslice,
    RetryEnables,
    GrReset(bool),
}

impl Op {
    /// Teardown may use runlist 0 while the GR reset is in flight. The enables that it repeats are
    /// a part of it.
    fn teardown(self) -> bool {
        matches!(
            self,
            Op::Stop(_) | Op::Free(_) | Op::Evict(_) | Op::Recover | Op::RetryEnables
        )
    }
    fn schedule(self) -> bool {
        matches!(self, Op::ScheduleGroup(_) | Op::ScheduleChannel(..))
    }
}

impl std::fmt::Display for Op {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let name = |index: &usize| char::from(b'A' + *index as u8);
        let runlist = |index: &usize| ["graphics", "copy"][*index];
        match self {
            Op::Alloc { delayed: true } => write!(f, "allocate a delayed channel"),
            Op::Alloc { delayed: false } => write!(f, "allocate a channel"),
            Op::BindContext(c) => write!(f, "bind the context of {}", name(c)),
            Op::BindEngine(c, e) => write!(f, "bind {} to the {} engine", name(c), runlist(e)),
            Op::ScheduleGroup(form) => write!(f, "schedule the group {form:?}"),
            Op::ScheduleChannel(c, form) => write!(f, "schedule channel {} {form:?}", name(c)),
            Op::Stop(c) => write!(f, "free the physical channel of {}", name(c)),
            Op::Free(c) => write!(f, "free {}", name(c)),
            Op::Evict(c) => write!(f, "EVICT_CTX of {}", name(c)),
            Op::Recover => write!(f, "fault recovery of the group"),
            Op::ScheduleOther(e) => write!(f, "schedule the other group ({})", runlist(e)),
            Op::SetTimeslice => write!(f, "set the timeslice of the group"),
            Op::RetryEnables => write!(f, "retry the owed enables"),
            Op::GrReset(true) => write!(f, "a GR reset begins"),
            Op::GrReset(false) => write!(f, "the GR reset ends"),
        }
    }
}

/// An engine step that can fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Step {
    Bind(u32),
    Enable(u32),
    Disable(u32),
    Unbind(u32),
    RunlistBegin(u32),
    RunlistEntry(u32),
    RunlistSubmit(u32),
    RunlistWait(u32),
    Preempt(u32),
    GroupOnGpu(u32),
    Evict(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Once,
    /// A preempt that times out, but `rc_recover_preempt_timeout` succeeds.
    Recovered,
    /// The later steps of the operation fail too.
    Lasting,
}

/// The step with this number of an operation fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fault {
    step: usize,
    kind: Kind,
}

/// The engine double: it keeps [`Hw`] and checks the invariants that a single step can break.
struct Gpu {
    hw: Hw,
    /// `group_on_gpu` reads the group's status, as on GV100. Else it answers `false`.
    volta: bool,
    faults: Vec<Fault>,
    steps: Vec<Step>,
    recovered: bool,
    op: Op,
    /// The state when the operation began.
    before: Hw,
    /// The channel that a channel schedule is for.
    target: Set,
    joins_ours: bool,
    building: Set,
    /// Channels that this operation tried to bind, to enable, and to disable after that.
    bind_tried: Set,
    enable_tried: Set,
    undone: Set,
    /// Channels whose last disable failed.
    not_disabled: Set,
    /// Channels that a schedule or an allocation enabled.
    switched_on: Set,
    violation: Option<(&'static str, String)>,
}

impl Gpu {
    fn new(volta: bool) -> Self {
        Self {
            hw: Hw::default(),
            volta,
            faults: Vec::new(),
            steps: Vec::new(),
            recovered: false,
            op: Op::Recover,
            before: Hw::default(),
            target: 0,
            joins_ours: false,
            building: 0,
            bind_tried: 0,
            enable_tried: 0,
            undone: 0,
            not_disabled: 0,
            switched_on: 0,
            violation: None,
        }
    }
    fn begin(&mut self, op: Op, target: Set, faults: &[Fault]) {
        self.faults.clear();
        self.faults.extend_from_slice(faults);
        self.steps.clear();
        self.op = op;
        self.before = self.hw;
        self.target = target;
        self.joins_ours = matches!(op, Op::Alloc { .. });
        self.bind_tried = 0;
        self.enable_tried = 0;
        self.undone = 0;
        self.not_disabled = 0;
        self.switched_on = 0;
        self.violation = None;
    }
    fn fail(&mut self, rule: &'static str, detail: String) {
        self.violation.get_or_insert((rule, detail));
    }
    fn require(&mut self, holds: bool, rule: &'static str, id: u32) {
        if !holds {
            self.fail(rule, format!("channel id {id}"));
        }
    }
    /// Counts the step. Returns whether it fails.
    fn step(&mut self, step: Step) -> bool {
        let number = self.steps.len();
        self.steps.push(step);
        let hit = |fault: &&Fault| match fault.kind {
            Kind::Lasting => fault.step <= number,
            _ => fault.step == number,
        };
        let fault = self.faults.iter().find(hit);
        self.recovered = fault.is_some_and(|fault| fault.kind == Kind::Recovered);
        fault.is_some()
    }
    fn status(failed: bool) -> NvStatus {
        if failed {
            TIMEOUT
        } else {
            status::OK
        }
    }
    fn settle(&mut self) {
        self.hw.loaded |= self.hw.loadable();
    }
    /// The channels of the group are off the GPU now. One that can be loaded does not stay off.
    fn confirm_off(&mut self, group: Set) {
        self.hw.loaded &= !group | self.hw.loadable();
    }
    fn members_of(&self, group: u32) -> Set {
        if group == 0 {
            self.hw.ours
        } else {
            // Each other group has one channel, allocated in the order of the groups.
            bit(group - 1)
        }
    }

    /// Rules for a step that starts a channel: a bind, an enable or its first listing.
    fn check_start(&mut self, id: u32) {
        let (hw, before, channel) = (self.hw, self.before, bit(id));
        let left = hw.unrecovered & hw.group_of(id);
        let rule = if left & (hw.listed() | hw.loaded) != 0 {
            "a channel starts while a recovery of its group is not confirmed"
        } else if left & !hw.evicted != 0 {
            "a channel starts while a member that a recovery left bound is not unbound"
        } else {
            "a channel starts while an evicted member that a recovery left bound is not unbound"
        };
        self.require(left == 0, rule, id);
        self.require(
            hw.stopped & channel == 0,
            "a stopped channel starts again",
            id,
        );
        self.require(
            hw.waiting & channel == 0 || self.target == channel,
            "a delayed channel starts without its own schedule",
            id,
        );
        // A group that runs and whose own schedule is complete is not scheduled again.
        let runs = before.group_runs();
        if let Op::ScheduleChannel(..) = self.op {
            self.require(
                self.target == channel || !runs || before.open,
                "a channel starts with the schedule of another one in a group that runs",
                id,
            );
        }
        self.require(
            self.op.schedule() || matches!(self.op, Op::Alloc { .. }) || hw.on & channel != 0,
            "an operation that is not a schedule starts a channel",
            id,
        );
    }
}

impl Engine for Gpu {
    fn bind(&mut self, _: u32, id: u32, _: u32) -> NvStatus {
        let listed = self.hw.bound & self.hw.listed() & !self.hw.evicted;
        self.require(
            listed & bit(id) == 0,
            "a schedule repeats the bind of a started channel",
            id,
        );
        self.check_start(id);
        self.bind_tried |= bit(id);
        let failed = self.step(Step::Bind(id));
        if !failed {
            self.hw.bound |= bit(id);
            self.hw.evicted &= !bit(id);
            self.settle();
        }
        Self::status(failed)
    }
    fn enable(&mut self, _: u32, id: u32, _: Instance) -> NvStatus {
        // The members that run go on after a preempt of their group, also in a schedule: a freed
        // channel can retire there.
        let goes_on = self.undone & self.hw.on & bit(id) != 0;
        self.undone &= !bit(id);
        if !goes_on {
            self.require(
                !self.op.schedule() || self.hw.staged & self.hw.loadable() & bit(id) == 0,
                "a schedule repeats the enable of a started channel",
                id,
            );
            self.check_start(id);
            self.enable_tried |= bit(id);
        }
        let failed = self.step(Step::Enable(id));
        if !failed {
            self.hw.enabled |= bit(id);
            if !goes_on {
                self.switched_on |= bit(id);
            }
            self.settle();
        }
        Self::status(failed)
    }
    fn disable(&mut self, _: u32, id: u32) -> NvStatus {
        self.undone |= bit(id);
        let failed = self.step(Step::Disable(id));
        self.not_disabled |= bit(id);
        if !failed {
            self.not_disabled &= !bit(id);
            self.hw.enabled &= !bit(id);
        }
        Self::status(failed)
    }
    fn unbind(&mut self, _: u32, id: u32) -> NvStatus {
        self.require(
            self.hw.listed() & bit(id) == 0,
            "a channel is unbound while a runlist can list it",
            id,
        );
        self.require(
            self.hw.loaded & bit(id) == 0,
            "a channel is unbound before its group is confirmed off the GPU",
            id,
        );
        let failed = self.step(Step::Unbind(id));
        if !failed {
            self.hw.bound &= !bit(id);
        }
        Self::status(failed)
    }
    fn runlist_begin(&mut self, _: u32, runlist: u32) -> NvStatus {
        self.building = 0;
        Self::status(self.step(Step::RunlistBegin(runlist)))
    }
    fn runlist_group(&mut self, _: u32, header: [u32; 4]) -> NvStatus {
        // Every entry that fails ends the image in the same way, so one of them is a step.
        if self.building != 0 {
            return status::OK;
        }
        Self::status(self.step(Step::RunlistEntry(header[2])))
    }
    fn runlist_channel(&mut self, _: u32, entry: [u32; 4]) -> NvStatus {
        self.building |= bit(entry[2] & 0xfff);
        status::OK
    }
    fn runlist_submit(&mut self, _: u32, runlist: u32) -> NvStatus {
        let (index, image) = (runlist_index(runlist), self.building);
        let added = image & !self.hw.possible[index];
        for id in 0..Set::BITS {
            if added & bit(id) != 0 {
                self.check_start(id);
                self.require(
                    runlist != 0 || !self.hw.gr_reset,
                    "a channel is submitted on runlist 0 while the GR reset is in flight",
                    id,
                );
                self.require(
                    runlist != 0 || self.hw.context_bound & bit(id) != 0,
                    "a graphics channel starts without its context binding",
                    id,
                );
            }
            if image & bit(id) != 0 {
                self.require(
                    self.hw.bound & bit(id) != 0,
                    "a runlist image lists an unbound channel",
                    id,
                );
            }
        }
        let failed = self.step(Step::RunlistSubmit(runlist));
        if failed {
            self.hw.possible[index] |= image;
        } else {
            self.hw.possible[index] = image;
            self.hw.confirmed[index] = image;
        }
        self.settle();
        let ours = self.hw.ours;
        if self.hw.possible[0] & ours != 0 && self.hw.possible[1] & ours != 0 {
            self.fail("the group is on two runlists", String::new());
        }
        Self::status(failed)
    }
    fn runlist_wait(&mut self, _: u32, runlist: u32) -> NvStatus {
        Self::status(self.step(Step::RunlistWait(runlist)))
    }
    fn preempt_group(&mut self, _: u32, group: u32, wait: bool, _: Option<u32>) -> NvStatus {
        if !wait {
            return status::OK;
        }
        let failed = self.step(Step::Preempt(group));
        if !failed {
            self.confirm_off(self.members_of(group));
        }
        Self::status(failed)
    }
    fn rc_recover_preempt_timeout(&mut self, _: u32, _: u32, _: bool) -> bool {
        self.recovered
    }
    fn group_on_gpu(&mut self, _: u32, group: u32) -> bool {
        if !self.volta {
            return false;
        }
        let on = self.step(Step::GroupOnGpu(group));
        if !on {
            self.confirm_off(self.members_of(group));
        }
        on
    }
    /// The live engine answers OK also when the preempt inside timed out.
    fn evict_ctx(&mut self, _: u32, group: u32, id: u32, _: Instance) -> NvStatus {
        if !self.step(Step::Evict(id)) {
            self.hw.enabled &= !bit(id);
            self.confirm_off(self.members_of(group));
        }
        status::OK
    }
    fn instance_alloc(&mut self, _: u32, id: u32) -> Result<Instance, NvStatus> {
        self.require(
            (self.hw.allocated | self.hw.in_use()) & bit(id) == 0,
            "the id of a channel in use is given out again",
            id,
        );
        self.hw.allocated |= bit(id);
        if self.joins_ours {
            self.hw.ours |= bit(id);
        }
        Ok(Instance {
            address: 0x10_0000 + 0x1000 * u64::from(id),
            aperture: Aperture::Video,
        })
    }
    fn instance_free(&mut self, _: u32, id: u32, _: Instance) {
        for (still, rule) in [
            (
                self.hw.bound,
                "an instance is freed while its channel is bound",
            ),
            (
                self.hw.listed(),
                "an instance is freed while a runlist can list its channel",
            ),
            (
                self.hw.loaded,
                "an instance is freed before its group is confirmed off the GPU",
            ),
        ] {
            if still & bit(id) != 0 {
                // This one says more than a rule that an earlier step broke.
                self.violation = Some((rule, format!("channel id {id}")));
            }
        }
        // The id is free for another channel.
        let keep = !bit(id);
        for set in [
            &mut self.hw.allocated,
            &mut self.hw.enabled,
            &mut self.hw.ours,
            &mut self.hw.waiting,
            &mut self.hw.context_bound,
            &mut self.hw.on,
            &mut self.hw.stopped,
            &mut self.hw.evicted,
            &mut self.hw.unrecovered,
            &mut self.hw.left_on,
            &mut self.hw.unfinished,
            &mut self.hw.staged,
            &mut self.hw.refused,
        ] {
            *set &= keep;
        }
    }
    fn method_buffers_free(&mut self, _: u32, group: u32) {
        if self.members_of(group) & self.hw.in_use() != 0 {
            let detail = format!("group id {group}");
            self.fail(
                "method buffers are freed while the group can use them",
                detail,
            );
        }
    }
    fn gr_reset_in_flight(&self, _: u32) -> bool {
        self.hw.gr_reset
    }

    // The rest has no part in the lifecycle.
    fn present(&self, _: u32) -> bool {
        true
    }
    fn kernel_ids(&mut self, _: u32) -> KernelIds {
        KernelIds {
            channel_blocks: 0,
            groups: 0,
            channels: Set::BITS,
        }
    }
    fn engine_runlist(&mut self, _: u32, engine: u32) -> Option<u32> {
        test_runlist(engine)
    }
    fn ramfc_policy(&mut self, _: u32) -> RamfcPolicy {
        RamfcPolicy {
            flag_3f9: false,
            engine_mode_84c: None,
            subdevice: 0,
        }
    }
    fn timestamp(&mut self, _: u32) -> [u32; 2] {
        [0; 2]
    }
    fn dummy_page(&mut self, _: u32) -> Option<u64> {
        None
    }
    fn method_buffers_alloc(&mut self, _: u32, _: u32) -> Result<[u64; RUNQUEUES], NvStatus> {
        Ok([0x1000, 0x2000])
    }
    fn instance_begin(&mut self, _: u32, _: Instance, _: Phase) -> NvStatus {
        status::OK
    }
    fn instance_end(&mut self, _: u32, _: Instance, _: Phase) {}
    fn instance_zero(&mut self, _: u32, _: Instance, _: u32, _: u32) -> NvStatus {
        status::OK
    }
    fn instance_write(&mut self, _: u32, _: Instance, _: &[(u32, u32)]) -> NvStatus {
        status::OK
    }
    fn instance_write64(&mut self, _: u32, _: Instance, _: u32, _: u64) -> NvStatus {
        status::OK
    }
    fn instance_flush(&mut self, _: u32, _: Instance) {}
    fn instance_modify(&mut self, _: u32, _: Instance, _: u32, _: u32, _: u32) -> NvStatus {
        status::OK
    }
    fn userd_clear(&mut self, _: u32, _: u64, _: u32) -> NvStatus {
        status::OK
    }
    fn channel_idle(&mut self, _: u32, _: u32) {}
    fn channel_status(&mut self, _: u32, _: u32) -> u32 {
        0
    }
    fn bus_flush(&mut self, _: u32) {}
    fn runlist_flush(&mut self, _: u32) {}
    fn timeslice_fields(&mut self, _: u32, _: u64) -> Result<(u8, u8), NvStatus> {
        Err(status::NOT_SUPPORTED)
    }
    fn set_timeslice(&mut self, _: u32, _: Option<u32>, _: u32, _: u64) -> NvStatus {
        status::OK
    }
    fn gr_object_alloc(&mut self, _: u32, _: &GrObject) -> NvStatus {
        status::OK
    }
    fn gr_object_free(&mut self, _: u32, _: &GrObject) {}
    fn gr_context_buffers(
        &mut self,
        _: u32,
        _: u32,
        _: &mut [ContextBuffer; CONTEXT_BUFFERS],
    ) -> Result<usize, NvStatus> {
        Err(status::INVALID_STATE)
    }
}

/// The fields of a record that decide what the driver does with the channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Record {
    handle: u32,
    id: u32,
    runlist: u32,
    runlist_set: bool,
    physical: bool,
    context_bound: bool,
    disables: u32,
    bound: bool,
    enabled: bool,
    on_runlist: bool,
    removal: u8,
    /// `stop_began`, `recovery_unconfirmed`, `enable_staged`, `enable_owed`, `flag_3b0`.
    flags: [bool; 5],
    retiring: bool,
}

const OWED: usize = 3;
const DELAYED: usize = 4;

fn record_of(ch: &Channel) -> Record {
    Record {
        handle: ch.handle,
        id: ch.id,
        runlist: ch.runlist,
        runlist_set: ch.runlist_set,
        physical: ch.physical != 0,
        context_bound: ch.context_bound,
        disables: ch.disables,
        bound: ch.bound,
        enabled: ch.enabled,
        on_runlist: ch.on_runlist,
        removal: ch.runlist_removal_state,
        flags: [
            ch.stop_began,
            ch.recovery_unconfirmed,
            ch.enable_staged,
            ch.enable_owed,
            ch.flag_3b0,
        ],
        retiring: ch.retire_pending,
    }
}

/// A schedule of the group still has work to do.
fn schedule_pending(group: &Group) -> u8 {
    group.schedule_pending as u8
}

/// The driver's record and the hardware after a sequence.
#[derive(Clone)]
struct State {
    groups: Vec<Option<Group>>,
    shares: Vec<Option<Share>>,
    channels: Vec<Option<Channel>>,
    roots: Vec<Option<Vec<(u64, bool)>>>,
    hw: Hw,
}

type Key = (Hw, [Option<Record>; RECORDS + 3], (u32, bool, bool, u8));

/// A hasher that is quick in a debug build: the search hashes each state.
#[derive(Default)]
struct Multiply(u64);

type Fast = BuildHasherDefault<Multiply>;

impl Hasher for Multiply {
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_u64(u64::from(*byte));
        }
    }
    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    fn write_u8(&mut self, value: u8) {
        self.write_u64(u64::from(value));
    }
    fn write_u16(&mut self, value: u16) {
        self.write_u64(u64::from(value));
    }
    fn write_u32(&mut self, value: u32) {
        self.write_u64(u64::from(value));
    }
    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }
    fn write_isize(&mut self, value: isize) {
        self.write_u64(value as u64);
    }
    fn finish(&self) -> u64 {
        self.0 ^ self.0 >> 32
    }
}

fn handle(member: usize) -> u32 {
    GROUP + 1 + member as u32
}

/// The table under test with its engine.
struct Model {
    table: Table,
    gpu: Gpu,
    os: TestOs,
    resolver: Fixed,
    /// States from which these operations reach this goal.
    ended: HashSet<(Key, Goal, Vec<Op>), Fast>,
}

/// What an ending has to reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Goal {
    /// No record and no hardware state of the group's channels is left.
    Released,
    /// This member runs.
    Runs(usize),
}

impl Model {
    /// The three groups, each other one with a running channel.
    fn new(volta: bool) -> Self {
        let mut model = Self {
            table: Table::new(),
            gpu: Gpu::new(volta),
            os: TestOs::default(),
            ended: HashSet::default(),
            resolver: Fixed {
                space: SpaceInfo {
                    handle: SPACE_7,
                    space_id: 0,
                    space: VaSpace {
                        externally_owned: true,
                        ..VaSpace::DEVICE_DEFAULT
                    },
                    directory: Some(DIRECTORY),
                },
                memory: MemoryInfo {
                    handle: USERD,
                    gpu: GPU,
                    size: 0x20_0000,
                    window: (0, 0x20_0000),
                    backing: Backing::Video {
                        offset: 0,
                        bytes: 0x20_0000,
                        page: 0x20_0000,
                        pte_kind: 0,
                        scatter_id: 0,
                    },
                },
            },
        };
        for group in [GROUP, OTHERS[0], OTHERS[1]] {
            let result = model.table.group_alloc(
                &mut model.gpu,
                &model.resolver,
                &GroupRequest {
                    client: CLIENT,
                    handle: group,
                    gpu: GPU,
                    va_mode: 2,
                    params: &group_params(0, SPACE_7, 0),
                    internal: &internal(group),
                },
            );
            assert_eq!(result, status::OK);
        }
        for (index, group) in OTHERS.into_iter().enumerate() {
            assert_eq!(model.alloc(group, group + 1, false), status::OK);
            model.table.set_context_bound(CLIENT, group + 1, true);
            let Model { table, gpu, .. } = &mut model;
            gpu.hw.context_bound |= bit(index as u32);
            gpu.op = Op::ScheduleGroup(PLAIN);
            let engine = ENGINES[index].to_le_bytes();
            let bound = table.channel_bind(gpu, CLIENT, group + 1, &engine);
            assert_eq!(bound, status::OK);
            assert_eq!(model.schedule(group), status::OK);
        }
        model.gpu.hw.on = model.gpu.hw.enabled;
        model
    }

    fn state(&self) -> State {
        State {
            groups: self.table.groups.to_vec(),
            shares: self.table.shares.to_vec(),
            channels: self.table.channels.to_vec(),
            roots: (self.table.roots.iter())
                .map(|list| list.as_ref().map(|list| list.to_vec()))
                .collect(),
            hw: self.gpu.hw,
        }
    }
    fn load(&mut self, state: &State) {
        fill(&mut self.table.groups, &state.groups);
        fill(&mut self.table.shares, &state.shares);
        fill(&mut self.table.channels, &state.channels);
        for index in 0..self.table.roots.len() {
            self.table.roots.clear_slot(index);
            if let Some(Some(saved)) = state.roots.get(index) {
                let mut list = DynVec::new();
                assert!(saved.iter().all(|root| list.try_push(*root)));
                self.table.roots[index] = Some(list);
            }
        }
        if let Some(free) = self.table.roots.iter().position(Option::is_none) {
            self.table.roots.release_empty(free);
        }
        self.table.unique = 0x100;
        // The order of creation is kept, and the numbers don't grow with the sequence.
        for index in 0..state.channels.len() {
            let Some(cid) = state.channels[index].map(|channel| channel.cid) else {
                continue;
            };
            let older = state.channels.iter().flatten().filter(|c| c.cid < cid);
            let rank = older.count() as u32;
            self.table.channels[index].as_mut().unwrap().cid = rank;
        }
        self.gpu.hw = state.hw;
    }

    fn records(&self) -> impl Iterator<Item = Record> + '_ {
        self.table.channels.iter().flatten().map(record_of)
    }
    /// The records of the group under test and the retiring ones.
    fn ours(&self) -> impl Iterator<Item = Record> + '_ {
        self.records()
            .filter(|record| self.gpu.hw.ours & bit(record.id) != 0)
    }
    fn member(&self, member: usize) -> Option<Record> {
        self.records()
            .find(|record| !record.retiring && record.handle == handle(member))
    }
    /// Without the slots of `roots`: each list has the same content, and [`Self::check`] makes sure
    /// that each channel has its own.
    fn key(&self) -> Key {
        let mut records = [None; RECORDS + 3];
        for (slot, channel) in records.iter_mut().zip(self.table.channels.iter()) {
            *slot = channel.as_ref().map(record_of);
        }
        let group = self.table.group(CLIENT, GROUP).unwrap();
        let group = (
            group.runlist,
            group.runlist_assigned,
            group.in_use,
            schedule_pending(&group),
        );
        (self.gpu.hw, records, group)
    }

    fn alloc(&mut self, group: u32, handle: u32, delayed: bool) -> NvStatus {
        let flags = u32::from(delayed) << 6;
        let mut params = ChannelParams {
            flags,
            ..ChannelParams::workload(0, 0, 0)
        }
        .bytes();
        self.table.channel_alloc(
            &mut self.gpu,
            &mut self.os,
            &self.resolver,
            &|_| Some(1),
            &mut ChannelRequest {
                class: channel::CLASS_CHANNEL,
                client: CLIENT,
                handle,
                parent: group,
                parent_is_group: true,
                va_mode: 2,
                gpu: GPU,
                admin: false,
                allow_sysmem_userd: false,
                owner: IsolationId(1),
                userd_owner: UserdFileOwner(1),
                params: &mut params,
                internal: &internal(handle),
            },
        )
    }
    fn schedule(&mut self, group: u32) -> NvStatus {
        self.schedule_form(group, PLAIN)
    }
    fn schedule_form(&mut self, group: u32, form: [u8; 3]) -> NvStatus {
        self.table
            .schedule(&mut self.gpu, &self.resolver, CLIENT, group, &form)
    }

    /// A channel that can fault.
    fn faulted(&self) -> Option<usize> {
        let bound = self.gpu.hw.bound;
        (0..MEMBERS).find(|m| self.member(*m).is_some_and(|r| bound & bit(r.id) != 0))
    }
    fn possible(&self, op: Op) -> bool {
        let live = |member: &usize| self.member(*member);
        let retiring = |index: usize| {
            let runlist = RUNLISTS[index];
            self.records().any(|r| r.retiring && r.runlist == runlist)
        };
        match op {
            Op::Alloc { .. } => {
                self.ours().count() < RECORDS && (0..MEMBERS).any(|m| self.member(m).is_none())
            }
            Op::BindContext(c) => {
                live(&c).is_some_and(|r| !r.context_bound && !(r.runlist_set && r.runlist != 0))
            }
            Op::BindEngine(c, _) => live(&c).is_some_and(|r| !r.runlist_set),
            Op::ScheduleGroup(_) => true,
            Op::ScheduleChannel(c, _) | Op::Free(c) => live(&c).is_some(),
            Op::Stop(c) => live(&c).is_some_and(|r| r.physical),
            Op::Evict(c) => live(&c).is_some(),
            Op::Recover => self.faulted().is_some(),
            // Without a retiring channel there it does nothing.
            Op::ScheduleOther(index) => retiring(index),
            Op::SetTimeslice => self.table.group(CLIENT, GROUP).unwrap().in_use,
            Op::RetryEnables => self.records().any(|r| r.flags[OWED]),
            Op::GrReset(on) => self.gpu.hw.gr_reset != on,
        }
    }

    /// Runs one operation with these faults, then checks the invariants on the result.
    fn run(&mut self, op: Op, faults: &[Fault]) -> NvStatus {
        let target = match op {
            Op::ScheduleChannel(c, _) => self.member(c).map_or(0, |r| bit(r.id)),
            _ => 0,
        };
        self.gpu.begin(op, target, faults);
        let counts = op.schedule().then(|| self.disable_counts());
        let result = self.call(op);
        self.after(op, result);
        self.check();
        if let Some(counts) = counts
            && result != status::OK
            && !self
                .gpu
                .steps
                .iter()
                .any(|step| matches!(step, Step::RunlistSubmit(_)))
            && counts != self.disable_counts()
        {
            let rule = "a schedule that was undone does not give the disable count back";
            self.gpu.fail(rule, format!("before: {counts:?}"));
        }
        result
    }
    fn disable_counts(&self) -> [Option<u32>; MEMBERS] {
        std::array::from_fn(|member| self.member(member).map(|record| record.disables))
    }

    fn call(&mut self, op: Op) -> NvStatus {
        if let Op::BindContext(c) = op {
            self.gpu.hw.context_bound |= bit(self.member(c).unwrap().id);
        }
        let faulted = self.faulted();
        let Model {
            table,
            gpu,
            os,
            resolver,
            ..
        } = self;
        match op {
            Op::Alloc { delayed } => {
                let free = (0..MEMBERS).find(|m| self.member(*m).is_none()).unwrap();
                let result = self.alloc(GROUP, handle(free), delayed);
                if let Some(record) = self.member(free).filter(|_| delayed) {
                    self.gpu.hw.waiting |= bit(record.id);
                }
                result
            }
            Op::BindContext(c) => {
                assert!(table.set_context_bound(CLIENT, handle(c), true));
                status::OK
            }
            Op::BindEngine(c, e) => {
                table.channel_bind(gpu, CLIENT, handle(c), &ENGINES[e].to_le_bytes())
            }
            Op::ScheduleGroup(form) => self.schedule_form(GROUP, form),
            Op::ScheduleChannel(c, form) => {
                table.channel_schedule(gpu, resolver, CLIENT, handle(c), &form)
            }
            Op::Stop(c) => {
                let physical = table.physical_of(CLIENT, handle(c)).unwrap();
                table.internal_free(gpu, CLIENT, physical);
                status::OK
            }
            Op::Free(c) => {
                // The resource server frees the physical channel first.
                if let Some(physical) = table.physical_of(CLIENT, handle(c)) {
                    table.internal_free(gpu, CLIENT, physical);
                }
                table.channel_free(gpu, CLIENT, handle(c));
                status::OK
            }
            Op::Evict(c) => {
                let mut params = [0u8; 20];
                put(&mut params, 16, handle(c));
                table.evict_ctx(gpu, CLIENT, &params)
            }
            Op::Recover => {
                let channel = table.channel(CLIENT, handle(faulted.unwrap())).unwrap();
                let address = channel.instance.address;
                let recovered = table.rc_recover_by_instance(gpu, os, GPU, address, 31, 1);
                assert!(recovered.is_some());
                status::OK
            }
            Op::ScheduleOther(index) => self.schedule(OTHERS[index]),
            Op::SetTimeslice => table.set_timeslice(gpu, CLIENT, GROUP, &0x800u64.to_le_bytes()),
            Op::RetryEnables => {
                table.retry_owed_enables(gpu);
                status::OK
            }
            Op::GrReset(on) => {
                gpu.hw.gr_reset = on;
                status::OK
            }
        }
    }

    /// Updates what the operations asked for so far.
    fn after(&mut self, op: Op, result: NvStatus) {
        let (before, target) = (self.gpu.before, self.gpu.target);
        let (tried, bound) = (self.gpu.enable_tried, self.gpu.bind_tried);
        let started = self.gpu.switched_on & self.gpu.hw.enabled;
        let submitted = matches!(self.gpu.steps.last(), Some(Step::RunlistSubmit(_)));
        let live = self.live_ids();
        let hw = &mut self.gpu.hw;
        let member = |member: usize| {
            let record = self.table.channel(CLIENT, handle(member));
            record.map_or(0, |channel| bit(channel.id))
        };
        match op {
            Op::ScheduleGroup(form) | Op::ScheduleChannel(_, form) => {
                // `_nv019339rm` ends the delay before the first step, for any member, is tried.
                if (bound | tried) != 0 {
                    hw.waiting &= !target;
                }
                let whole_group = !before.group_runs() || before.open;
                hw.on |= started & hw.ours;
                let added = hw.ours & hw.listed() & !before.listed();
                let enables = form[0] != 0 && form[1] == 0;
                if result != status::OK && whole_group {
                    hw.unfinished |= added;
                    hw.open |= submitted;
                } else if result == status::OK && enables {
                    // The next schedule completes a group schedule that was not confirmed.
                    let mut missing = before.unfinished & !hw.enabled & !hw.unrecovered;
                    if form != PLAIN {
                        missing = 0;
                    }
                    hw.unfinished = 0;
                    hw.open = false;
                    for record in self.table.channels.iter().flatten().map(record_of) {
                        let owed = record.disables != 0 || record.flags[OWED];
                        if missing & bit(record.id) != 0 && !owed {
                            let detail = format!("channel id {}", record.id);
                            let rule = "a schedule leaves out the enable of an unfinished one";
                            self.gpu.violation.get_or_insert((rule, detail));
                        }
                    }
                }
            }
            Op::Alloc { .. } => hw.on |= started & hw.ours,
            Op::Recover => {
                hw.on &= !hw.ours;
                hw.unfinished = 0;
                hw.open = false;
                // Not the freed ones: their own stop has the rest to do.
                hw.unrecovered |= before.ours & live & (before.in_use() | hw.enabled);
                hw.left_on = before.ours & live & self.gpu.not_disabled & !hw.in_use();
            }
            Op::Evict(c) => {
                hw.on &= !member(c);
                hw.unfinished &= !member(c);
                if result == status::OK {
                    hw.evicted |= hw.ours & hw.bound;
                } else {
                    hw.refused |= member(c);
                }
            }
            Op::Stop(c) => hw.stopped |= member(c),
            _ => {}
        }
        // The free of a channel, also the one of an allocation that fails, is a stop too.
        hw.stopped |= hw.ours & !live;
        hw.on &= !hw.stopped;
        if submitted {
            hw.staged |= started & hw.listed();
        }
        hw.staged &= hw.on;
        hw.unfinished &= !hw.stopped;
        hw.refused &= hw.enabled & !hw.on;
        hw.unrecovered &= hw.in_use() | hw.enabled;
        hw.evicted &= hw.bound;
    }
    fn live_ids(&self) -> Set {
        self.records()
            .filter(|record| !record.retiring)
            .fold(0, |ids, record| ids | bit(record.id))
    }

    /// The rules for the state between two operations.
    fn check(&mut self) {
        let hw = self.gpu.hw;
        let started = self.gpu.bind_tried | self.gpu.enable_tried;
        let pending = schedule_pending(&self.table.group(CLIENT, GROUP).unwrap()) != 0;
        let mut known = 0;
        let mut broken = None;
        for record in self.table.channels.iter().flatten().map(record_of) {
            let channel = bit(record.id);
            known |= channel;
            let has = |set: Set| set & channel != 0;
            let confirmed = has(hw.confirmed[0] | hw.confirmed[1]);
            let full_stop = record.bound || (record.physical && !record.flags[DELAYED]);
            let rule =
                if hw.gr_reset && !self.gpu.op.teardown() && record.runlist == 0 && has(started) {
                    "a channel starts on runlist 0 while the GR reset is in flight"
                } else if has(hw.in_use()) && !record.retiring && !full_stop {
                    "the free of a channel in the hardware would do no teardown"
                } else if has(hw.listed())
                    && !record.on_runlist
                    && record.removal == 0
                    && !record.retiring
                {
                    "the record does not know that a runlist can list the channel"
                } else if record.on_runlist && !has(hw.listed()) {
                    "the record says that a runlist lists the channel, but none can"
                } else if record.on_runlist && !confirmed && !pending && !has(hw.unrecovered) {
                    "nothing submits again for a channel whose listing is not confirmed"
                } else if record.enabled && !has(hw.on) {
                    "the record would switch on a channel that was switched off"
                } else if has(hw.on) && !record.enabled {
                    "the record forgets that the channel should run"
                } else if record.enabled && !has(hw.enabled) && !record.flags[OWED] {
                    "a channel that should run is off, and no enable is owed"
                } else if has(hw.enabled) && !has(hw.on | hw.unrecovered | hw.stopped | hw.refused)
                {
                    "the record does not know that a channel is on"
                } else {
                    continue;
                };
            broken.get_or_insert((rule, format!("channel id {}", record.id)));
        }
        if (hw.allocated | hw.in_use()) & !known != 0 {
            broken.get_or_insert(("a channel without a record is in use", String::new()));
        }
        let owned: Vec<_> = (self.table.channels.iter().flatten())
            .map(|channel| channel.roots.expect("the space has a directory"))
            .collect();
        let shared = (1..owned.len()).any(|index| owned[..index].contains(&owned[index]));
        let occupied = |slot: &usize| self.table.roots[*slot].is_some();
        if shared || !owned.iter().all(occupied) || self.table.roots.count() != owned.len() {
            let rule = "the page directory lists are not one for each channel";
            broken.get_or_insert((rule, format!("slots {owned:?}")));
        }
        if let Some((rule, detail)) = broken {
            self.gpu.fail(rule, detail);
        }
    }

    /// Runs an ending: nothing fails any more, and `goal` must be reached. An ending that comes to
    /// the state of an earlier one is not run to its end again. Returns whether it ran to its end.
    fn finish(&mut self, ops: &[Op], goal: Goal) -> bool {
        let mut passed = Vec::new();
        for (index, op) in ops.iter().enumerate() {
            if !self.possible(*op) {
                continue;
            }
            let here = (self.key(), goal, ops[index..].to_vec());
            if self.ended.contains(&here) {
                return false;
            }
            passed.push(here);
            self.run(*op, &[]);
            if self.gpu.violation.is_some() {
                return false;
            }
        }
        match goal {
            Goal::Released if self.ours().count() != 0 || self.gpu.hw.ours != 0 => {
                self.gpu
                    .fail("a freed channel is never released", String::new());
            }
            Goal::Runs(member) if !self.runs(member) => {
                let name = char::from(b'A' + member as u8);
                let detail = format!("channel {name}");
                self.gpu.fail("a channel never starts", detail);
            }
            _ => {}
        }
        if self.gpu.violation.is_some() {
            return false;
        }
        self.ended.extend(passed);
        true
    }

    /// After the faults and the reset end, plain frees and schedules must release everything, and
    /// the group must take a new channel.
    fn check_release(&mut self) {
        self.gpu.hw.gr_reset = false;
        let mut end: Vec<Op> = (0..MEMBERS).map(Op::Free).collect();
        end.extend([0, 1].map(Op::ScheduleOther));
        let start = [
            Op::Alloc { delayed: true },
            Op::BindContext(0),
            Op::ScheduleChannel(0, PLAIN),
            Op::ScheduleChannel(0, PLAIN),
        ];
        if self.finish(&end, Goal::Released) {
            self.finish(&start, Goal::Runs(0));
        }
    }
    fn runs(&self, member: usize) -> bool {
        self.member(member)
            .is_some_and(|record| self.gpu.hw.running() & bit(record.id) != 0)
    }

    /// The block after a recovery ends with the teardown of the members that it could not take out,
    /// or whose stop began. Then `member` starts with its own schedule.
    fn check_start_of(&mut self, member: usize) {
        self.gpu.hw.gr_reset = false;
        let blocked = |model: &Self, m: usize| {
            let record = model.member(m);
            let hw = &model.gpu.hw;
            record.is_some_and(|r| (hw.unrecovered | hw.left_on | hw.stopped) & bit(r.id) != 0)
        };
        let mut end: Vec<Op> = (0..MEMBERS)
            .filter(|m| blocked(self, *m))
            .map(Op::Free)
            .collect();
        end.extend([0, 1].map(Op::ScheduleOther));
        end.extend((0..MEMBERS).map(Op::BindContext));
        end.extend([Op::ScheduleChannel(member, PLAIN); 2]);
        self.finish(&end, Goal::Runs(member));
    }
    /// Whether `member`'s own schedule has to start it, once the block after a recovery ended.
    fn can_start(&self, member: usize) -> bool {
        let hw = &self.gpu.hw;
        let Some(record) = self.member(member) else {
            return false;
        };
        let channel = bit(record.id);
        // Its runlist is not the one that the group runs on: stock refuses it.
        let elsewhere = record.runlist_set
            && self
                .ours()
                .any(|other| other.runlist_set && other.runlist != record.runlist);
        let elsewhere = elsewhere
            || record.runlist_set && hw.ours & hw.possible[1 - runlist_index(record.runlist)] != 0;
        channel & (hw.stopped | hw.unrecovered | hw.left_on | hw.listed()) == 0
            && record.disables <= 1
            && !elsewhere
    }
}

/// Puts `saved` back into its slab, which only grows. The next allocation takes the first free slot.
fn fill<T: Copy>(slab: &mut Slab<T, 0>, saved: &[Option<T>]) {
    let (slots, added) = slab.as_mut_slice().split_at_mut(saved.len());
    slots.copy_from_slice(saved);
    added.fill(None);
    if let Some(free) = slab.iter().position(Option::is_none) {
        slab.release_empty(free);
    }
}

/// Handles for the internal children that the allocation of `object` makes.
fn internal(object: u32) -> impl Fn(u32, u32) -> Option<u32> {
    let count = Cell::new(0);
    move |_, _| {
        count.set(count.get() + 1);
        Some(0x8000_0000 | object << 8 | count.get())
    }
}

struct Node {
    parent: usize,
    op: Op,
    faults: Vec<Fault>,
    depth: usize,
    state: State,
}

struct Search {
    model: Model,
    /// Before the start sequences.
    empty: State,
    nodes: Vec<Node>,
    seen: HashMap<Key, usize, Fast>,
    found: BTreeMap<String, String>,
    runs: usize,
    limits: Limits,
}

/// The most operations after a start, the most faults, and the most of both together.
#[derive(Clone, Copy)]
struct Limits {
    depth: usize,
    faults: usize,
    total: usize,
}

const NONE: usize = usize::MAX;

impl Search {
    fn new(volta: bool, limits: Limits) -> Self {
        let model = Model::new(volta);
        Self {
            empty: model.state(),
            model,
            nodes: Vec::new(),
            seen: HashMap::default(),
            found: BTreeMap::new(),
            runs: 0,
            limits,
        }
    }

    fn state_of(&self, node: usize) -> State {
        let node = self.nodes.get(node).map(|node| &node.state);
        node.unwrap_or(&self.empty).clone()
    }
    fn line(&mut self, text: &mut String, number: usize, node: usize) {
        let (op, faults) = (self.nodes[node].op, self.nodes[node].faults.clone());
        let state = self.state_of(self.nodes[node].parent);
        self.model.load(&state);
        let result = self.model.run(op, &faults);
        self.describe(text, number, result);
    }
    fn describe(&self, text: &mut String, number: usize, result: NvStatus) {
        let gpu = &self.model.gpu;
        write!(text, "  {number}. {}", gpu.op).unwrap();
        for fault in &gpu.faults {
            let Some(step) = gpu.steps.get(fault.step) else {
                continue;
            };
            write!(text, ", {step:?} (step {}) fails", fault.step).unwrap();
            text.push_str(match fault.kind {
                Kind::Once => "",
                Kind::Recovered => ", the engine recovery succeeds",
                Kind::Lasting => ", and each later step",
            });
        }
        if result != status::OK {
            write!(text, " -> {:#x}", result.0).unwrap();
        }
        text.push('\n');
    }

    /// Keeps the first sequence for each rule and kind of operation.
    fn report(&mut self, parent: usize, result: NvStatus, ending: Option<Op>) {
        let (rule, detail) = self.model.gpu.violation.clone().unwrap();
        let gpu = &self.model.gpu;
        let last = ending.unwrap_or(gpu.op);
        let kind = format!("{last:?}");
        let kind = kind.split(['(', ' ']).next().unwrap();
        let kind = format!("{rule} [{kind}]");
        if self.found.contains_key(&kind) {
            return;
        }
        let mut tail = String::new();
        let mut path = Vec::new();
        let mut at = parent;
        while at != NONE {
            path.push(at);
            at = self.nodes[at].parent;
        }
        let number = path.len() + 1;
        self.describe(&mut tail, number, result);
        writeln!(tail, "  steps of {number}: {:?}", self.model.gpu.steps).unwrap();
        let mut text = format!("{rule} ({detail})\n");
        for (index, node) in path.iter().rev().enumerate() {
            self.line(&mut text, index + 1, *node);
        }
        text.push_str(&tail);
        self.found.insert(kind, text);
    }

    fn operations(&self) -> Vec<Op> {
        let mut ops = vec![
            Op::Alloc { delayed: false },
            Op::Alloc { delayed: true },
            Op::Recover,
            Op::ScheduleOther(0),
            Op::ScheduleOther(1),
            Op::SetTimeslice,
            Op::RetryEnables,
            Op::GrReset(true),
            Op::GrReset(false),
        ];
        ops.extend(FORMS.map(Op::ScheduleGroup));
        for member in 0..MEMBERS {
            ops.extend(FORMS.map(|form| Op::ScheduleChannel(member, form)));
            ops.extend([Op::Stop(member), Op::Free(member), Op::Evict(member)]);
            ops.extend([Op::BindContext(member), Op::BindEngine(member, 0)]);
            ops.push(Op::BindEngine(member, 1));
        }
        ops.retain(|op| self.model.possible(*op));
        ops
    }

    /// Runs `op` from the node without a fault, then with each fault, and each second one after it.
    fn expand(&mut self, parent: usize, op: Op, used: usize) {
        let state = self.state_of(parent);
        self.model.load(&state);
        let result = self.model.run(op, &[]);
        let expected =
            (result == status::OK && op.schedule()).then_some((self.model.gpu.hw, self.disables()));
        let steps = self.model.gpu.steps.clone();
        self.visit(parent, &[], used, result);
        self.fail_steps(&state, parent, op, used, &[], &steps, expected.as_ref());
    }
    fn disables(&self) -> Vec<(u32, u32)> {
        let live = self.model.ours().filter(|record| !record.retiring);
        live.map(|record| (record.id, record.disables)).collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn fail_steps(
        &mut self,
        state: &State,
        parent: usize,
        op: Op,
        used: usize,
        faults: &[Fault],
        steps: &[Step],
        expected: Option<&(Hw, Vec<(u32, u32)>)>,
    ) {
        let Limits {
            faults: most,
            total,
            ..
        } = self.limits;
        let depth = self.nodes[parent].depth + 1;
        if used + faults.len() >= most.min(total.saturating_sub(depth)) {
            return;
        }
        let first = faults.last().map_or(0, |fault| fault.step + 1);
        for step in first..steps.len() {
            for kind in [Kind::Once, Kind::Recovered, Kind::Lasting] {
                let applies = match kind {
                    Kind::Once => true,
                    Kind::Recovered => matches!(steps[step], Step::Preempt(_)),
                    Kind::Lasting => step + 1 < steps.len(),
                };
                if !applies {
                    continue;
                }
                let mut faults = faults.to_vec();
                faults.push(Fault { step, kind });
                self.model.load(state);
                let result = self.model.run(op, &faults);
                let steps = self.model.gpu.steps.clone();
                let entered = self.visit(parent, &faults, used + faults.len(), result);
                if let Some(expected) = expected.filter(|_| entered && result != status::OK) {
                    self.check_retry(parent, op, expected);
                }
                if kind != Kind::Lasting {
                    self.fail_steps(state, parent, op, used, &faults, &steps, expected);
                }
            }
        }
    }

    /// The same schedule again, without a fault, gives what it would have given at first.
    fn check_retry(&mut self, parent: usize, op: Op, expected: &(Hw, Vec<(u32, u32)>)) {
        let failed = self.model.gpu.faults.clone();
        let after = self.model.state();
        self.runs += 1;
        let mut result = self.model.run(op, &[]);
        if self.model.gpu.violation.is_none() && result != status::OK {
            result = self.model.run(op, &[]);
        }
        if self.model.gpu.violation.is_none() && self.model.possible(Op::RetryEnables) {
            self.model.run(Op::RetryEnables, &[]);
        }
        let same = expected.0.running() & !self.model.gpu.hw.running() == 0
            && self.disables() == expected.1
            && result == status::OK;
        if same && self.model.gpu.violation.is_none() {
            return;
        }
        let detail = format!("{:?} instead of {:?}", self.disables(), expected.1);
        self.model.gpu.fail(
            "the retry of a failed schedule does not complete it",
            detail,
        );
        self.nodes.push(Node {
            parent,
            op,
            faults: failed,
            depth: 0,
            state: after,
        });
        self.report(self.nodes.len() - 1, result, None);
        self.nodes.pop();
    }

    /// Checks the state that the model is in and keeps it if it is new. Returns whether it is.
    fn visit(&mut self, parent: usize, faults: &[Fault], used: usize, result: NvStatus) -> bool {
        self.runs += 1;
        if self.model.gpu.violation.is_some() {
            self.report(parent, result, None);
            return false;
        }
        let key = self.model.key();
        let known = self.seen.get(&key).copied();
        if known.is_some_and(|known| known <= used) {
            return false;
        }
        self.seen.insert(key, used);
        let depth = if parent == NONE {
            0
        } else {
            self.nodes[parent].depth + 1
        };
        let state = self.model.state();
        let op = self.model.gpu.op;
        self.nodes.push(Node {
            parent,
            op,
            faults: faults.to_vec(),
            depth,
            state: state.clone(),
        });
        if known.is_none() {
            let node = self.nodes.len() - 1;
            self.model.check_release();
            self.end(node, op);
            for member in 0..MEMBERS {
                self.model.load(&state);
                if self.model.can_start(member) {
                    self.model.check_start_of(member);
                    self.end(node, op);
                }
            }
            self.model.load(&state);
            // The caller reads the steps and the faults of the operation.
            self.model.gpu.faults = faults.to_vec();
        }
        true
    }
    fn end(&mut self, node: usize, op: Op) {
        self.runs += 1;
        if self.model.gpu.violation.is_some() {
            self.report(node, status::OK, Some(op));
        }
    }

    /// Every sequence within the limits after each start.
    fn explore(&mut self, starts: &[Start]) {
        let Limits { depth, total, .. } = self.limits;
        let mut next = 0;
        for (start, faulty) in starts {
            let mut parent = NONE;
            for (index, op) in start.iter().enumerate() {
                let faults = faulty.iter().find(|(at, _)| *at == index);
                let faults: &[Fault] = faults.map_or(&[], |(_, faults)| faults);
                let state = self.state_of(parent);
                self.model.load(&state);
                assert!(self.model.possible(*op), "{op}");
                let result = self.model.run(*op, faults);
                if self.model.gpu.violation.is_some() {
                    self.report(parent, result, None);
                }
                let state = self.model.state();
                self.nodes.push(Node {
                    parent,
                    op: *op,
                    faults: faults.to_vec(),
                    depth: usize::MAX,
                    state,
                });
                parent = self.nodes.len() - 1;
            }
            // A start with faults counts as one operation, to limit the run time.
            self.nodes[parent].depth = usize::from(!faulty.is_empty());
            self.seen.insert(self.model.key(), 0);
        }
        let first = self.nodes.len();
        while next < self.nodes.len() {
            // The faults of the sequence count, without those of the start.
            let mut used = 0;
            let mut at = next;
            while at != NONE && at >= first {
                used += self.nodes[at].faults.len();
                at = self.nodes[at].parent;
            }
            let here = self.nodes[next].depth;
            if here < depth && here + used < total {
                self.model.load(&self.nodes[next].state.clone());
                for op in self.operations() {
                    self.expand(next, op, used);
                }
            }
            next += 1;
        }
    }
}

const NORMAL: Op = Op::Alloc { delayed: false };
const DELAYED_CHANNEL: Op = Op::Alloc { delayed: true };
const COPY: usize = 1;

/// The operations, and the faults of some of them, by index.
type Start = (&'static [Op], &'static [(usize, &'static [Fault])]);

const fn once(step: usize) -> Fault {
    let kind = Kind::Once;
    Fault { step, kind }
}
const fn lasting(step: usize) -> Fault {
    let kind = Kind::Lasting;
    Fault { step, kind }
}

/// A recovered group whose only channel was freed. Its next channel is the only one.
const REJOINED: [Op; 8] = [
    NORMAL,
    Op::BindEngine(0, COPY),
    Op::ScheduleGroup(PLAIN),
    Op::Recover,
    Op::Free(0),
    NORMAL,
    Op::BindContext(0),
    Op::ScheduleGroup(PLAIN),
];

const STARTS: [Start; 13] = [
    // A running copy group with a delayed channel.
    (
        &[
            NORMAL,
            Op::BindEngine(0, COPY),
            DELAYED_CHANNEL,
            Op::ScheduleGroup(PLAIN),
        ],
        &[],
    ),
    // Two running channels and a delayed one.
    (
        &[
            NORMAL,
            Op::BindEngine(0, COPY),
            NORMAL,
            DELAYED_CHANNEL,
            Op::ScheduleGroup(PLAIN),
        ],
        &[],
    ),
    // A group that was emptied and joined again while it is in use.
    (
        &[
            NORMAL,
            Op::BindEngine(0, COPY),
            Op::ScheduleGroup(PLAIN),
            Op::Free(0),
            DELAYED_CHANNEL,
            Op::BindContext(0),
        ],
        &[],
    ),
    // The same after a recovery.
    (REJOINED.split_at(7).0, &[]),
    // A graphics group.
    (
        &[
            NORMAL,
            Op::BindContext(0),
            Op::ScheduleGroup(PLAIN),
            DELAYED_CHANNEL,
            DELAYED_CHANNEL,
            Op::BindContext(2),
        ],
        &[],
    ),
    // A recovered copy group with a delayed channel.
    (
        &[
            NORMAL,
            Op::BindEngine(0, COPY),
            DELAYED_CHANNEL,
            Op::ScheduleGroup(PLAIN),
            Op::Recover,
        ],
        &[],
    ),
    // The undo of a failed start left the channel bound.
    (&REJOINED, &[(7, &[lasting(1)])]),
    // The submission of a group schedule was not confirmed.
    (&REJOINED, &[(7, &[once(4)])]),
    // The same, and EVICT_CTX.
    (
        &[
            NORMAL,
            Op::BindContext(0),
            Op::ScheduleGroup(PLAIN),
            Op::Evict(0),
        ],
        &[(2, &[lasting(1)])],
    ),
    // The undo of a failed start left the delayed channel enabled, and a recovery failed.
    (
        &[
            NORMAL,
            Op::BindEngine(0, COPY),
            DELAYED_CHANNEL,
            Op::ScheduleGroup(PLAIN),
            Op::ScheduleChannel(1, PLAIN),
            DELAYED_CHANNEL,
            Op::Recover,
        ],
        &[(4, &[once(2), once(3)]), (6, &[lasting(0)])],
    ),
    // A recovery could not unbind a channel after EVICT_CTX.
    (
        &[
            NORMAL,
            Op::BindEngine(0, COPY),
            DELAYED_CHANNEL,
            Op::ScheduleGroup(PLAIN),
            Op::Evict(0),
            Op::Recover,
        ],
        &[(5, &[once(6)])],
    ),
    // A freed channel that can still be listed, and a delayed one for another runlist.
    (
        &[
            NORMAL,
            Op::BindEngine(0, COPY),
            Op::ScheduleGroup(PLAIN),
            Op::Free(0),
            DELAYED_CHANNEL,
            Op::BindContext(0),
        ],
        &[(3, &[lasting(5)])],
    ),
    // The same for a graphics runlist whose submission was not confirmed.
    (
        &[
            NORMAL,
            Op::BindContext(0),
            Op::ScheduleGroup(PLAIN),
            Op::Free(0),
            DELAYED_CHANNEL,
        ],
        &[(2, &[once(4)]), (3, &[lasting(0)])],
    ),
];

/// Runs the search and prints a sequence for each rule that was broken.
fn explore(volta: bool, limits: Limits) {
    let mut search = Search::new(volta, limits);
    search.explore(&STARTS);
    std::println!("{} states, {} runs", search.seen.len(), search.runs);
    let mut text = String::new();
    for (kind, sequence) in &search.found {
        writeln!(text, "== {kind}\n{sequence}").unwrap();
    }
    assert!(search.found.is_empty(), "\n{text}");
}

/// After each start two operations with two faults, three with one, and four without a fault.
const SHORT: Limits = Limits {
    depth: 4,
    faults: 2,
    total: 4,
};

#[test]
fn every_short_channel_lifecycle_keeps_the_invariants() {
    explore(false, SHORT);
}

#[test]
fn every_short_channel_lifecycle_keeps_the_invariants_on_volta() {
    // Only the reap reads the status that GV100 has, so one operation less.
    explore(true, Limits { total: 3, ..SHORT });
}

/// The exhaustive run, for a change of the lifecycle code. `CHANNEL_MODEL` is the most operations
/// after a start and the most faults; `4,2` takes three minutes in a debug build:
///
/// ```text
/// CHANNEL_MODEL=3,2 cargo test -p nv-rs-core --lib every_longer_channel_lifecycle -- --ignored --nocapture
/// ```
#[test]
#[ignore = "takes minutes"]
fn every_longer_channel_lifecycle_keeps_the_invariants() {
    let limits = std::env::var("CHANNEL_MODEL").unwrap_or("4,2".into());
    let (depth, faults) = limits.split_once(',').unwrap();
    let (depth, faults) = (depth.parse().unwrap(), faults.parse().unwrap());
    let total = depth + faults;
    let limits = Limits {
        depth,
        faults,
        total,
    };
    for volta in [false, true] {
        explore(volta, limits);
    }
}
