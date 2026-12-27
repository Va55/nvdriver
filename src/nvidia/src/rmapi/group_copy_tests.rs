//! `RM_DUP_OBJECT` of a channel group, through the RM entry that a client uses. The statuses and
//! what is left after each free are those of an offline run of stock 580.178.04 on a GV100.
use super::*;

const COPY: u32 = 0x5c00_0013;
const COPY2: u32 = 0x5c00_0014;
const SHARE1: u32 = 0x5c00_0015;
/// A copy engine.
const ENGINE: u32 = 15;
const FULL: u32 = status::INSUFFICIENT_RESOURCES.0;

impl World {
    fn dup(&mut self, from: u32, client: u32, parent: u32, to: u32) -> u32 {
        let mut top = [0u8; 0x1c];
        for (at, value) in [client, parent, to, self.client, from].iter().enumerate() {
            put(&mut top, at * 4, *value);
        }
        let who = self.who;
        let (result, top, _) = self.call(&who, escape::RM_DUP_OBJECT, true, &top, &[], &mut []);
        assert_eq!(result, 0);
        word(&top, 24)
    }
    fn copy(&mut self, from: u32, to: u32) -> u32 {
        self.dup(from, self.client, DEVICE, to)
    }
    fn group(&mut self, space: u32) {
        let params = group_params(0, space, ENGINE);
        assert_eq!(self.alloc(DEVICE, TSG, channel::CLASS_GROUP, &params).0, 0);
    }
    fn share_in(&mut self, group: u32, handle: u32, id: u32) -> u32 {
        let params = share_params(SPACE, 2, id);
        self.alloc(group, handle, channel::CLASS_SHARE, &params).0
    }
    fn join_in(&mut self, group: u32, handle: u32, n: u64, share: u32) -> u32 {
        let params = ChannelParams::workload(n, 0, share);
        self.channel(group, handle, &params).0
    }
    /// Objects of the client, then groups, shares and channels.
    fn count(&self) -> [usize; 4] {
        let table = &self.node.classes.channels;
        [
            self.node.server.resource_count(),
            table.groups.iter().flatten().count(),
            table.shares.iter().flatten().count(),
            table.channels.iter().flatten().count(),
        ]
    }
    /// How many groups ended since the last call.
    fn ended(&mut self) -> usize {
        let log = self.engine.take();
        let end = |line: &&String| line.starts_with("method-buffers-free");
        log.iter().filter(end).count()
    }
}

#[test]
fn the_last_handle_ends_the_group() {
    for (first, second) in [(TSG, COPY), (COPY, TSG)] {
        let mut world = World::new();
        let client = world.client;
        let empty = world.count();
        world.group(0);
        assert_eq!((world.copy(TSG, COPY), world.copy(COPY, COPY2)), (0, 0));
        // Not there yet: work under a copy next to the first handle (SD-3312).
        assert_eq!(world.share_in(COPY, SHARE1, 0), 0x56);
        assert_eq!(world.join_in(COPY, CH1, 1, 0), 0x56);
        assert_eq!(world.share_in(TSG, SHARE, 0), 0);
        assert_eq!(world.join_in(TSG, CH0, 0, SHARE), 0);
        let bind = channel::CMD_CHANNEL_BIND;
        assert_eq!(world.control(CH0, bind, &ENGINE.to_le_bytes()).0, 0);
        // A schedule through a copy starts the channel of the group.
        let schedule = channel::CMD_SCHEDULE;
        assert_eq!(world.control(COPY, schedule, &[1, 0, 0]).0, 0);
        let table = &mut world.node.classes.channels;
        let made = table.channel(client, CH0).unwrap();
        assert!(made.on_runlist && made.enabled);
        let kernel = world.engine.kernel_ids(GPU);
        let used = table.group_ids_in_use(GPU, &kernel);
        assert_eq!(used, kernel.groups.count_ones() + 1);
        let at = made.instance.address;
        world.engine.sm_errors = [sm_error(at, 0, 6, 0xe)].into();
        table.keep_sm_errors(&mut world.engine, GPU, at);
        world.engine.take();

        assert_eq!((world.free(first), world.ended()), (0, 0));
        // The channel goes with its own handle only, and the errors stay with the group.
        let table = &world.node.classes.channels;
        let kept = (first != TSG).then_some(made);
        assert_eq!(table.channel(client, CH0), kept);
        assert_eq!(table.sm_errors((client, second)).count(), 1);
        let group = table.group(client, second).unwrap();
        let there = |child: u32| world.node.server.object(client, child).is_some();
        assert!(there(group.context) && there(group.graphics_context));
        assert_eq!((world.free(second), world.ended()), (0, 0));

        // A copy that never had a channel keeps the group, and takes its first channel now.
        assert_eq!(world.count()[1..], [1, 0, 0]);
        assert_eq!(world.share_in(COPY2, SHARE, 0), 0);
        assert_eq!(world.join_in(COPY2, CH0, 0, SHARE), 0);
        let again = world.node.classes.channels.channel(client, CH0).unwrap();
        assert_eq!(again.group_id, made.group_id);
        // A new group at a freed handle is another group.
        world.group(0);
        let table = &world.node.classes.channels;
        assert_ne!(table.group(client, TSG).unwrap().id, made.group_id);
        assert_eq!(table.sm_errors((client, TSG)).count(), 0);
        assert_eq!((world.free(TSG), world.ended()), (0, 1));
        assert_eq!((world.free(COPY2), world.ended()), (0, 1));
        assert_eq!(world.count(), empty);
    }
}

/// Stock makes the last two of these copies (SD-3312).
#[test]
fn a_refused_copy_leaves_nothing() {
    let mut world = World::new();
    let client = world.client;
    let other = world.root(0x1000);
    world.populate(other);
    world.group(0);
    let before = world.count();
    assert_eq!(world.copy(TSG, SPACE), 0x19);
    assert_eq!(world.copy(0x777, COPY), 0x57);
    assert_eq!(world.dup(TSG, other, DEVICE, COPY), 0x56);
    assert_eq!(world.dup(TSG, client, client, COPY), 0x56);
    assert_eq!(world.count(), before);
}

/// Channels without a context share, in the address space of the group.
#[test]
fn a_copy_of_a_legacy_group_takes_channels_and_ends_with_the_address_space() {
    let mut world = World::new();
    world.group(SPACE);
    assert_eq!(world.join_in(TSG, CH0, 0, 0), 0);
    assert_eq!(world.copy(TSG, COPY), 0);
    assert_eq!(world.free(TSG), 0);
    assert_eq!(world.join_in(COPY, CH0, 0, 0), 0);
    assert_eq!(world.copy(COPY, COPY2), 0);
    world.engine.take();
    assert_eq!((world.free(SPACE), world.ended()), (0, 1));
    assert_eq!(world.count()[1..], [0; 3]);
}

/// Without room for the copy or for one of its children nothing is left, and the group goes on.
#[test]
fn a_copy_that_fails_half_way_is_taken_back() {
    let mut world = World::new();
    world.group(0);
    let before = world.count();
    super::super::slab::fail::set(Some("Group"));
    assert_eq!(world.copy(TSG, COPY), FULL);
    super::super::slab::fail::set(None);
    assert_eq!(world.count(), before);
    let mut fill = 0x6000_0000;
    let space = [0u8; 0x38];
    let class = vaspace::CLASS_VASPACE;
    while world.alloc(DEVICE, fill, class, &space).0 == 0 {
        fill += 1;
    }
    // The copy and its two children: each of them was the one without room.
    for _ in 0..3 {
        let before = world.count();
        assert_eq!((world.copy(TSG, COPY), world.count()), (FULL, before));
        fill -= 1;
        assert_eq!(world.free(fill), 0);
    }
}

/// Every CUDA program uses the same handle numbers: the free in one client leaves the group of the
/// other. The copy gets all of the state, but not the notifier (stock: none under a copy).
#[test]
fn the_state_goes_to_the_copy_of_the_same_client() {
    let mut world = World::new();
    let clients = [world.client, world.root(0x1000)];
    world.populate(clients[1]);
    let params = group_params(NOTIFIER, 0, ENGINE);
    for client in clients {
        world.client = client;
        assert_eq!(world.alloc(DEVICE, TSG, channel::CLASS_GROUP, &params).0, 0);
        assert_eq!(world.copy(TSG, COPY), 0);
    }
    let slice = channel::CMD_SET_TIMESLICE;
    assert_eq!(world.control(COPY, slice, &5000u64.to_le_bytes()).0, 0);
    world.engine.take();
    let preempt = channel::CMD_PREEMPT;
    assert_eq!(world.control(COPY, preempt, &[1, 0, 0, 0, 0, 0, 0, 0]).0, 0);
    let log = world.engine.take();
    assert!(
        log.iter().any(|line| line.starts_with("preempt group=1 ")),
        "{log:?}"
    );
    let mut groups = world.node.classes.channels.groups.iter_mut().flatten();
    let first = groups.find(|group| (group.client, group.handle) == (clients[1], TSG));
    let first = first.unwrap();
    (first.in_use, first.mmu_fault, first.subcontexts) = (true, Some(7), 4);
    let first = *first;
    assert_eq!((first.id, first.timeslice_us), (1, 5000));
    assert_eq!(world.free(TSG), 0);
    let kept = |client| world.node.classes.channels.group(client, COPY).unwrap();
    let (other, copy) = (kept(clients[0]), kept(clients[1]));
    assert_eq!((other.copy_of, other.id), (Some(TSG), 0));
    let (context, graphics_context) = (copy.context, copy.graphics_context);
    let class = |child| world.node.server.object(clients[1], child).unwrap().class;
    let classes = [
        channel::CLASS_GROUP_CONTEXT,
        channel::CLASS_GRAPHICS_CONTEXT,
    ];
    assert_eq!([class(context), class(graphics_context)], classes);
    let same = channel::Group {
        handle: COPY,
        error_notifier: 0,
        context,
        graphics_context,
        ..first
    };
    assert_eq!(copy, same);
}

/// A copy below a device of another GPU (SD-3312).
#[test]
fn a_copy_stays_on_the_gpu_of_the_group() {
    let mut world = World::new();
    let mut gpu = v100();
    (
        gpu.card.gpu_id,
        gpu.card.pci_info.bus,
        gpu.card.minor_number,
    ) = (0xb400, 0xb4, 1);
    world.node.gpus.add(gpu).unwrap();
    world.node.gpu_open(1).unwrap();
    world.who.gpu_access = 3;
    let (client, second) = (world.client, 0x5c00_0060);
    let mut device = [0u8; 56];
    put(&mut device, 0, 1);
    put(&mut device, 4, client);
    device[48] = 2;
    assert_eq!(world.alloc(client, second, 0x80, &device).0, 0);
    world.group(0);
    assert_eq!(world.dup(TSG, client, second, COPY), 0x56);
}

/// The record of a copy can stand before the first one in the table. The other channels of the group
/// are off while a retired channel is taken off the GPU, and in a preempt through a copy.
#[test]
fn a_copy_in_front_does_not_hide_the_channels() {
    let mut world = World::new();
    world.group(0);
    assert_eq!((world.copy(TSG, COPY), world.free(TSG)), (0, 0));
    assert_eq!((world.copy(COPY, COPY2), world.copy(COPY, TSG)), (0, 0));
    let mut groups = world.node.classes.channels.groups.iter().flatten();
    assert_eq!(groups.next().unwrap().handle, TSG);
    assert_eq!(world.share_in(COPY, SHARE, 0), 0);
    let bind = channel::CMD_CHANNEL_BIND;
    for (n, ch) in [(0, CH0), (1, CH1)] {
        assert_eq!(world.join_in(COPY, ch, n, SHARE), 0);
        assert_eq!(world.control(ch, bind, &ENGINE.to_le_bytes()).0, 0);
    }
    assert_eq!(world.control(TSG, channel::CMD_SCHEDULE, &[1, 0, 0]).0, 0);
    world.engine.take();
    let preempt = channel::CMD_PREEMPT;
    assert_eq!(world.control(TSG, preempt, &[1, 0, 0, 0, 0, 0, 0, 0]).0, 0);
    let order = |log: Vec<String>, steps: [&str; 3]| {
        let at = |step: &&str| log.iter().position(|line| line.starts_with(*step));
        assert!(
            steps.iter().map(at).is_sorted() && at(&steps[0]).is_some(),
            "{log:?}"
        );
    };
    order(
        world.engine.take(),
        ["disable ch=1", "preempt group=0", "enable ch=1"],
    );
    world.engine.fail = Some(("preempt", status::TIMEOUT));
    assert_eq!(world.free(CH0), 0);
    world.engine.fail = None;
    world.engine.take();
    let table = &mut world.node.classes.channels;
    table.recover_retired_channels(&mut world.engine, GPU);
    order(
        world.engine.take(),
        ["disable ch=1", "unbind ch=0", "enable ch=1"],
    );
}

/// PROMOTE_CTX and EVICT_CTX name the group in their parameters, and a copy stands for the group there too.
#[test]
fn the_context_controls_take_a_copy() {
    let mut world = World::new();
    world.group(0);
    assert_eq!(world.share_in(TSG, SHARE, 0), 0);
    assert_eq!(world.join_in(TSG, CH0, 0, SHARE), 0);
    let bind = channel::CMD_CHANNEL_BIND;
    assert_eq!(world.control(CH0, bind, &ENGINE.to_le_bytes()).0, 0);
    assert_eq!(world.control(TSG, channel::CMD_SCHEDULE, &[1, 0, 0]).0, 0);
    assert_eq!(world.copy(TSG, COPY), 0);
    let mut params = [0u8; 560];
    put(&mut params, 16, COPY);
    params[40] = 1;
    for bound in [true, false] {
        let channels = &mut world.node.classes.channels;
        let result = if bound {
            channels.promote_ctx(&mut world.engine, world.client, &params)
        } else {
            channels.evict_ctx(&mut world.engine, world.client, &params[..20])
        };
        assert_eq!(result, status::OK);
        assert_eq!(record(&world, CH0).bound, bound);
    }
}
