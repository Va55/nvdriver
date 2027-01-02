//! `RM_DUP_OBJECT` of a channel group, through the RM entry that a client uses. The statuses and
//! what is left after each free are those of an offline run of stock 580.178.04 on a GV100.
use super::*;

const COPY: u32 = 0x5c00_0013;
const COPY2: u32 = 0x5c00_0014;
const SHARE1: u32 = 0x5c00_0015;
const CH2: u32 = 0x5c00_0022;
const SPACE_B: u32 = 0x5c00_0016;
/// A copy engine: a channel can join a running group there.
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
        let used = table.group_ids_in_use(GPU, &kernel, &world.engine);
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

/// Two handles with a share and a running channel each.
#[test]
fn the_channels_under_two_handles_are_in_one_group() {
    for (first, gone, rest, left, share) in
        [(TSG, CH0, COPY, CH1, SHARE1), (COPY, CH1, TSG, CH0, SHARE)]
    {
        let mut world = World::new();
        let client = world.client;
        world.group(0);
        assert_eq!(world.copy(TSG, COPY), 0);
        assert_eq!(world.share_in(TSG, SHARE, 0), 0);
        assert_eq!(world.share_in(COPY, SHARE1, 1), 0);
        // One id heap for all handles, but a share belongs to the handle it was made under.
        assert_eq!(world.share_in(COPY, CH2, 0), 0x51);
        assert_eq!(world.join_in(COPY, CH1, 1, SHARE), 0x36);
        assert_eq!(world.join_in(TSG, CH0, 0, SHARE1), 0x36);
        assert_eq!(world.join_in(TSG, CH0, 0, SHARE), 0);
        assert_eq!(world.join_in(COPY, CH1, 1, SHARE1), 0);
        for channel in [CH0, CH1] {
            let bind = channel::CMD_CHANNEL_BIND;
            let engine = ENGINE.to_le_bytes();
            assert_eq!(world.control(channel, bind, &engine).0, 0);
        }
        let schedule = channel::CMD_SCHEDULE;
        assert_eq!(world.control(COPY, schedule, &[1, 0, 0]).0, 0);
        let state = |world: &World, handle: u32| {
            let made = world.node.classes.channels.channel(client, handle)?;
            Some((made.group_id, made.on_runlist, made.enabled))
        };
        let running = state(&world, CH0);
        assert!(matches!(running, Some((_, true, true))));
        assert_eq!(state(&world, CH1), running);
        // The subcontext table of each channel has the shares of both handles, in one space here.
        for channel in [CH0, CH1] {
            let table = &world.node.classes.channels;
            let at = table.channel(client, channel).unwrap().instance.address;
            let word = |offset: u32| world.engine.word(at, offset);
            assert_eq!(word(0x298), Some(3));
            assert_eq!((word(0x2a0), word(0x2b0)), (word(0x200), word(0x200)));
        }
        world.engine.take();
        assert_eq!((world.free(first), world.ended()), (0, 0));
        assert_eq!((state(&world, gone), state(&world, left)), (None, running));
        assert_eq!(world.join_in(rest, CH2, 2, share), 0);
        assert_eq!(state(&world, CH2), running);
        let table = &world.node.classes.channels;
        assert_eq!(table.member_count(client, rest), 2);
        // A new group at the freed handle has none of the channels.
        world.engine.take();
        let params = group_params(0, 0, ENGINE);
        let new = world.alloc(DEVICE, first, channel::CLASS_GROUP, &params);
        assert_eq!((new.0, world.free(first), world.ended()), (0, 0, 1));
        assert_eq!(state(&world, left), running);
        assert_eq!((world.free(rest), world.ended()), (0, 1));
        assert_eq!(world.count()[1..], [0; 3]);
    }
}

/// Whether a group is a legacy group is the same for all its handles once it has a channel. The error
/// notifier of a group is that of its first handle only: a copy has none.
#[test]
fn a_mode_for_the_group_and_a_notifier_for_the_handle() {
    let mut world = World::new();
    let params = group_params(NOTIFIER, 0, ENGINE);
    assert_eq!(world.alloc(DEVICE, TSG, channel::CLASS_GROUP, &params).0, 0);
    assert_eq!(world.copy(TSG, COPY), 0);
    assert_eq!(world.share_in(TSG, SHARE, 0), 0);
    assert_eq!(world.share_in(COPY, SHARE1, 1), 0);
    assert_eq!(world.join_in(TSG, CH0, 0, SHARE), 0);
    assert_eq!(world.join_in(COPY, CH1, 1, 0), 0x1f);
    assert_eq!(world.join_in(COPY, CH1, 1, SHARE1), 0);
    let table = &world.node.classes.channels;
    let notifies = [CH0, CH1].map(|ch| table.channel(world.client, ch).unwrap().notifier.is_some());
    assert_eq!(notifies, [true, false]);
}

/// GPU-nice has one record for a group, under the handle that has the state.
#[test]
fn the_scheduling_policy_stays_with_the_group() {
    let mut world = World::new();
    let client = world.client;
    world.group(0);
    let nice = &mut world.node.gpu_nice;
    let made = nice.register_tsg(9, 1, 1000, b"mps", false, 0, GPU, client, TSG, 0, 1);
    assert!(made.is_some());
    assert_eq!((world.copy(TSG, COPY), world.copy(TSG, COPY2)), (0, 0));
    assert_eq!(world.share_in(TSG, SHARE, 0), 0);
    assert_eq!(world.share_in(COPY, SHARE1, 1), 0);
    for (n, group, share, channel) in [(0, TSG, SHARE, CH0), (1, COPY, SHARE1, CH1)] {
        assert_eq!(world.join_in(group, channel, n, share), 0);
        let nice = &mut world.node.gpu_nice;
        nice.attach_channel(client, TSG, channel, false);
    }
    for (gone, left, channels) in [(TSG, COPY, 1), (COPY, COPY2, 0)] {
        assert_eq!(world.free(gone), 0);
        let nice = &world.node.gpu_nice;
        assert_eq!(nice.active_tsg_count(), 1);
        assert_eq!(nice.tsg_channels(client, gone, &mut [0; 4]), 0);
        assert_eq!(nice.tsg_channels(client, left, &mut [0; 4]), channels);
    }
    assert_eq!(world.free(COPY2), 0);
    assert_eq!(world.node.gpu_nice.active_tsg_count(), 0);
}

/// `NVOS32_FUNCTION_HW_FREE`, which frees any object.
fn heap_free(world: &mut World, object: u32) -> u32 {
    let mut top = [0u8; 0xb8];
    put(&mut top, 0, world.client);
    put(&mut top, 8, 20);
    put(&mut top, 0x28, object);
    let who = world.who;
    let escape = escape::RM_VID_HEAP_CONTROL;
    let (result, top, _) = world.call(&who, escape, true, &top, &[], &mut []);
    assert_eq!(result, 0);
    word(&top, 0x14)
}

const GSP: u32 = 0x5c00_0070;
const DEVICE2: u32 = 0x5c00_0060;

type Free = fn(&mut World, u32) -> u32;
const WAYS: [(&str, Free); 3] = [
    ("RM_FREE", World::free),
    ("video heap", heap_free),
    ("subtree", |world, object| {
        let (os, engine) = (&mut world.os, &mut world.engine);
        world
            .node
            .free_native_subtree(os, engine, world.client, object);
        0
    }),
];

/// What the kernel side does at each allocation: a record for each group, and in it one for each channel.
fn track(world: &mut World) {
    let (client, table) = (world.client, &world.node.classes.channels);
    let nice = &mut world.node.gpu_nice;
    let groups = table.groups.iter().flatten();
    for group in groups.filter(|group| group.copy_of.is_none()) {
        let made = nice.register_tsg(9, 1, 0, b"mps", false, 0, GPU, client, group.handle, 0, 1);
        assert!(made.is_some());
    }
    for channel in table.channels.iter().flatten() {
        let made = nice.attach_channel(client, channel.group, channel.handle, false);
        assert!(made.is_some());
    }
}

/// GPU-nice has a record for each group of the channel table, with the channels that are in it now, and `more`.
fn assert_tracked(world: &mut World, more: usize, what: &str) {
    let (client, table) = (world.client, &world.node.classes.channels);
    let nice = &mut world.node.gpu_nice;
    let groups = table.groups.iter().flatten();
    let groups: Vec<u32> = groups
        .filter(|group| group.copy_of.is_none())
        .map(|group| group.handle)
        .collect();
    assert_eq!(nice.active_tsg_count(), groups.len() + more, "{what}");
    for group in groups {
        let mut has = [0; 4];
        let count = nice.tsg_channels(client, group, &mut has);
        let channels = table.channels.iter().flatten();
        let mut there: Vec<u32> = channels
            .filter(|channel| channel.group == group)
            .map(|channel| channel.handle)
            .collect();
        has[..count].sort_unstable();
        there.sort_unstable();
        assert_eq!(has[..count], there, "{what}");
        // The record itself is there, also without a channel.
        const PROBE: u32 = 0x5c00_0071;
        let found = nice.attach_channel(client, group, PROBE, false);
        assert!(found.is_some(), "{what}");
        nice.remove_channel(client, PROBE);
    }
}

/// Whatever is freed, and through whichever entry: the records of the groups and channels that end go with them. The
/// record of a group that goes on under another handle follows it. A record of a group that the server does not know
/// stays until the client ends, but the free of any object through RM_FREE drops it, as before.
#[test]
fn every_free_keeps_the_policy_records_equal_to_the_groups() {
    const ALONE: u32 = 0x5c00_0072;
    let orders: [&[u32]; 9] = [
        &[TSG, COPY, COPY2],
        &[COPY2, COPY, TSG],
        &[DEVICE, DEVICE2],
        &[DEVICE2, DEVICE],
        // The copy below the group ends first, and hands the group on again.
        &[TSG, DEVICE2],
        &[CH0, CH1, ALONE, TSG],
        // The channels end with their address space, the groups go on.
        &[SPACE, COPY2, TSG],
        &[SHARE, SHARE1],
        &[],
    ];
    let world = || {
        let mut world = World::new();
        let client = world.client;
        let mut device = [0u8; 56];
        put(&mut device, 4, client);
        device[48] = 2;
        assert_eq!(world.alloc(client, DEVICE2, 0x80, &device).0, 0);
        world.group(0);
        assert_eq!(world.dup(TSG, client, TSG, COPY), 0);
        assert_eq!(world.dup(TSG, client, DEVICE2, COPY2), 0);
        assert_eq!(world.share_in(COPY2, SHARE, 0), 0);
        assert_eq!(world.share_in(TSG, SHARE1, 1), 0);
        assert_eq!(world.join_in(COPY2, CH0, 0, SHARE), 0);
        assert_eq!(world.join_in(TSG, CH1, 1, SHARE1), 0);
        // A channel with an internal group of its own.
        let params = ChannelParams {
            space: SPACE,
            ..ChannelParams::workload(2, 0, 0)
        };
        assert_eq!(world.channel(DEVICE, ALONE, &params).0, 0);
        track(&mut world);
        assert_tracked(&mut world, 0, "made");
        let nice = &mut world.node.gpu_nice;
        let made = nice.register_tsg(9, 1, 0, b"gsp", false, 0, 9, client, GSP, 0, 1);
        assert!(made.is_some());
        let mut event = [0u8; 16];
        put(&mut event, 0, client);
        put(&mut event, 8, 5);
        assert_eq!(
            world.node.classes.events.alloc_os_event(1, &mut event),
            Ok(())
        );
        world
    };
    for (way, free) in WAYS {
        for order in orders {
            let mut world = world();
            let client = world.client;
            for &object in order {
                let what = format!("{way} {order:x?} {object:x}");
                assert_eq!(free(&mut world, object), 0, "{what}");
                let gsp = usize::from(way != "RM_FREE");
                assert_tracked(&mut world, gsp, &what);
            }
            assert_eq!(world.node.classes.events.os_event_count(), 1);
            if way == "subtree" {
                continue; // not for a client
            }
            assert_eq!(free(&mut world, client), 0, "{way}");
            assert_eq!(
                world.node.gpu_nice.active_tsg_count(),
                0,
                "{way} {order:x?}"
            );
            assert_eq!(world.node.classes.events.os_event_count(), 0, "{way}");
        }
    }
    let ends: [fn(&mut World); 2] = [
        |world| {
            let who = world.who.owner;
            world.node.close_full(&mut world.os, &mut world.engine, who);
        },
        |world| {
            let (os, engine) = (&mut world.os, &mut world.engine);
            assert!(world.node.close_client_full(os, engine, world.client));
        },
    ];
    for end in ends {
        let mut world = world();
        end(&mut world);
        assert_eq!(world.node.gpu_nice.active_tsg_count(), 0);
        assert_eq!(world.count()[1..], [0; 3]);
        assert_eq!(world.node.classes.events.os_event_count(), 0);
    }
}

/// The record of a group names a subdevice of its client. It loses that handle when the subdevice goes, alone or with
/// its device, and stays itself.
#[test]
fn the_end_of_a_subdevice_leaves_no_handle_in_the_policy_record() {
    const SUBDEVICE2: u32 = 0x5c00_0061;
    for (way, free) in WAYS {
        for freed in [SUBDEVICE2, DEVICE2] {
            let mut world = World::new();
            let client = world.client;
            let mut device = [0u8; 56];
            put(&mut device, 4, client);
            device[48] = 2;
            assert_eq!(world.alloc(client, DEVICE2, 0x80, &device).0, 0);
            assert_eq!(world.alloc(DEVICE2, SUBDEVICE2, 0x2080, &[0; 4]).0, 0);
            world.group(0);
            let nice = &mut world.node.gpu_nice;
            let made = nice.register_tsg(9, 1, 0, b"t", false, 0, GPU, client, TSG, SUBDEVICE2, 1);
            assert!(made.is_some());
            let named = |world: &mut World| {
                let nice = &mut world.node.gpu_nice;
                nice.attach_channel(client, TSG, CH0, false).unwrap();
                nice.attach_channel_by_handle(client, CH0, false).unwrap().0
            };
            assert_eq!(named(&mut world), SUBDEVICE2);
            assert_eq!(free(&mut world, freed), 0, "{way}");
            assert_eq!(named(&mut world), 0, "{way} {freed:x}");
        }
    }
}

/// The ids 0 and 1 of a legacy group are free again when no handle has a share or still gets one.
#[test]
fn the_ids_of_a_legacy_group_come_back() {
    for last in [CH0, COPY2] {
        let mut world = World::new();
        world.group(SPACE);
        assert_eq!(world.copy(TSG, COPY), 0);
        assert_eq!(world.join_in(TSG, CH0, 0, 0), 0);
        assert_eq!(world.join_in(COPY, CH1, 1, 0), 0);
        // This handle never makes its shares.
        assert_eq!(world.copy(TSG, COPY2), 0);
        let table = &world.node.classes.channels;
        let shares = [TSG, COPY].map(|group| table.group(world.client, group).unwrap());
        assert_eq!((world.free(CH0), world.free(CH1)), (0, 0));
        if last == CH0 {
            assert_eq!(world.free(COPY2), 0);
        }
        let shares = shares.map(|group| group.legacy_shares.unwrap());
        // The id 0 comes back with the second of its two shares.
        for (n, share) in shares.as_flattened().iter().enumerate() {
            if n < 3 || last == COPY2 {
                assert_eq!(world.share_in(TSG, SHARE, 0), 0x51);
            }
            assert_eq!(world.free(*share), 0);
        }
        if last == COPY2 {
            assert_eq!(world.share_in(TSG, SHARE, 0), 0x51);
            assert_eq!(world.free(COPY2), 0);
        }
        for group in [TSG, COPY] {
            assert_eq!(world.copy(group, COPY2), 0x57);
        }
        assert_eq!(world.share_in(TSG, SHARE, 0), 0);
        assert_eq!(world.share_in(COPY, SHARE1, 1), 0);
    }
}

/// The program frees a legacy share and takes its id for a share of its own. Stock: the share is made, in the space of
/// the group whatever space it names, and a copy of this handle is refused (0x57). So no handle makes a legacy share with the id of that share.
#[test]
fn a_legacy_group_without_one_of_its_shares_is_not_copied() {
    for (freed, own_share) in [(0, true), (0, false), (1, false)] {
        let mut world = World::new();
        world.group(SPACE);
        assert_eq!(world.join_in(TSG, CH0, 0, 0), 0);
        assert_eq!(world.free(CH0), 0);
        let table = &world.node.classes.channels;
        let shares = table.group(world.client, TSG).unwrap().legacy_shares;
        assert_eq!(world.free(shares.unwrap()[freed]), 0);
        if own_share {
            let class = vaspace::CLASS_VASPACE;
            assert_eq!(world.alloc(DEVICE, SPACE_B, class, &[0u8; 0x38]).0, 0);
            let params = share_params(SPACE_B, 2, 0);
            assert_eq!(world.alloc(TSG, SHARE, channel::CLASS_SHARE, &params).0, 0);
            let table = &world.node.classes.channels;
            let made = table.share(world.client, SHARE).unwrap();
            assert_eq!((made.veid, made.space), (0, SPACE));
            assert_eq!(world.share_in(TSG, SHARE1, 1), 0x51);
        }
        let before = world.count();
        assert_eq!(world.copy(TSG, COPY), 0x57);
        assert_eq!(world.count(), before);
        assert_eq!((world.free(TSG), world.ended()), (0, 1));
    }
}

/// A `GM107` group has one subcontext, so its legacy mode has the SYNC share alone. Stock copies such a group, and
/// refuses the copy (0x57) only once the client freed that share.
#[test]
fn a_legacy_group_with_one_share_is_copied() {
    let mut world = World::new();
    world.engine.mmu_v1_chip = Some(crate::gpu::legacy_hal::chip::ChipId::Gm107);
    world.engine.max_subcontexts = 1;
    let empty = world.count();
    world.group(SPACE);
    assert_eq!(world.join_in(TSG, CH0, 0, 0), 0);
    let shares = |world: &World, handle: u32| {
        let table = &world.node.classes.channels;
        table.group(world.client, handle).unwrap().legacy_shares
    };
    let ids = |world: &World| {
        let table = &world.node.classes.channels;
        table.group(world.client, TSG).unwrap().subcontexts
    };
    let [sync, asynchronous] = shares(&world, TSG).unwrap();
    assert!(sync != 0 && asynchronous == 0);
    assert_eq!(ids(&world), 1);

    // The copy gets a SYNC share of its own with its first channel, and can be copied too.
    assert_eq!(world.copy(TSG, COPY), 0);
    assert_eq!(ids(&world), 1);
    assert_eq!(world.join_in(COPY, CH1, 1, 0), 0);
    assert_eq!(ids(&world), 1);
    let [copied, asynchronous] = shares(&world, COPY).unwrap();
    assert!(copied != 0 && copied != sync && asynchronous == 0);
    assert_eq!(world.copy(COPY, COPY2), 0);
    assert_eq!(world.count()[1..], [3, 2, 2]);
    assert_eq!(world.free(COPY2), 0);

    // Without its SYNC share a handle is not copied. The other handle still is.
    assert_eq!((world.free(CH0), world.free(sync)), (0, 0));
    let before = world.count();
    assert_eq!(world.copy(TSG, COPY2), 0x57);
    assert_eq!(world.count(), before);
    assert_eq!(world.copy(COPY, COPY2), 0);
    for handle in [TSG, COPY, COPY2] {
        assert_eq!(world.ended(), 0);
        assert_eq!(world.free(handle), 0);
    }
    assert_eq!((world.ended(), world.count()), (1, empty));
}

/// The shares of another client, and the ones it has not made yet, keep no id, also with the same handles.
#[test]
fn another_client_keeps_no_id_of_a_legacy_group() {
    let mut world = World::new();
    let clients = [world.client, world.root(0x1000)];
    world.populate(clients[1]);
    for client in clients {
        world.client = client;
        world.group(SPACE);
        assert_eq!(world.join_in(TSG, CH0, 0, 0), 0);
    }
    // A handle of the first client's group without its shares.
    for copy in [false, true] {
        world.client = clients[0];
        assert!(!copy || world.copy(TSG, COPY) == 0);
        world.client = clients[1];
        if copy {
            assert_eq!(world.free(TSG), 0);
            world.group(SPACE);
            assert_eq!(world.join_in(TSG, CH0, 0, 0), 0);
        }
        let group = world.node.classes.channels.group(clients[1], TSG);
        assert_eq!(world.free(CH0), 0);
        for share in group.unwrap().legacy_shares.unwrap() {
            assert_eq!(world.free(share), 0);
        }
        assert_eq!(world.share_in(TSG, SHARE, 0), 0);
    }
}

/// Channels without a context share. Stock makes the two shares of a copy with the copy, here the
/// first channel under it does (SD-3312).
#[test]
fn each_handle_of_a_legacy_group_has_its_own_two_shares() {
    for copy_first in [true, false] {
        let mut world = World::new();
        world.group(SPACE);
        if copy_first {
            assert_eq!(world.copy(TSG, COPY), 0);
        }
        assert_eq!(world.join_in(TSG, CH0, 0, 0), 0);
        if !copy_first {
            assert_eq!(world.copy(TSG, COPY), 0);
        }
        assert_eq!(world.join_in(COPY, CH1, 1, 0), 0);
        assert_eq!(world.copy(COPY, COPY2), 0);
        assert_eq!(world.count()[1..], [3, 4, 2]);
        let share = |world: &World, handle: u32| {
            let table = &world.node.classes.channels;
            table.channel(world.client, handle).unwrap().share
        };
        assert_ne!(share(&world, CH0), share(&world, CH1));
        world.engine.take();
        assert_eq!(world.free(TSG), 0);
        assert_eq!(world.count()[1..], [2, 2, 1]);
        assert_eq!(world.join_in(COPY, CH2, 0, 0), 0);
        assert_eq!(share(&world, CH2), share(&world, CH1));
        assert_eq!((world.free(COPY), world.ended()), (0, 0));
        // Without a share or a channel the group is a legacy group still.
        assert_eq!(world.count()[1..], [1, 0, 0]);
        assert_eq!(world.share_in(COPY2, SHARE, 0), 0x51);
        assert_eq!(world.join_in(COPY2, CH0, 0, 0), 0);
        assert_eq!((world.free(COPY2), world.ended()), (0, 1));
        assert_eq!(world.count()[1..], [0; 3]);
    }
}

#[test]
fn the_end_of_the_address_space_ends_each_handle() {
    let mut world = World::new();
    world.group(SPACE);
    assert_eq!(world.copy(TSG, COPY), 0);
    assert_eq!(world.join_in(COPY, CH0, 0, 0), 0);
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
    assert_eq!(world.share_in(COPY, SHARE, 0), 0);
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
    (first.in_use, first.mmu_fault) = (true, Some(7));
    assert_ne!(first.subcontexts, 0);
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

/// A copied group record ahead of the state-owning record in `groups` must not cause
/// UVM unpin or deferred channel retirement to miss a live GR object on the owning group
/// and prematurely release the shared RM GR context.
#[test]
fn a_copy_in_front_does_not_release_live_rm_gr_ctx() {
    let mut world = World::new();
    world.engine.default_pdb = Some(DIRECTORY.address);
    let client = world.client;
    let rm_space = 0x5c00_7300;
    let obj_a = 0x5c00_7301;
    assert_eq!(
        world
            .alloc(DEVICE, rm_space, vaspace::CLASS_VASPACE, &[0u8; 0x38])
            .0,
        0
    );
    assert_eq!(
        world
            .alloc(DEVICE, TSG, channel::CLASS_GROUP, &group_params(0, 0, 1))
            .0,
        0
    );
    assert_eq!((world.copy(TSG, COPY), world.free(TSG)), (0, 0));
    assert_eq!((world.copy(COPY, COPY2), world.copy(COPY, TSG)), (0, 0));
    let first = world
        .node
        .classes
        .channels
        .groups
        .iter()
        .flatten()
        .next()
        .unwrap();
    assert_eq!((first.handle, first.copy_of), (TSG, Some(COPY)));

    assert_eq!(
        world
            .alloc(
                COPY,
                SHARE,
                channel::CLASS_SHARE,
                &share_params(rm_space, 1, 0)
            )
            .0,
        0
    );
    assert_eq!(
        world
            .alloc(
                COPY,
                SHARE1,
                channel::CLASS_SHARE,
                &share_params(SPACE, 1, 0)
            )
            .0,
        0
    );
    assert_eq!(
        world
            .channel(COPY, CH0, &ChannelParams::workload(0, rm_space, SHARE))
            .0,
        0
    );
    assert_eq!(
        world
            .channel(COPY, CH1, &ChannelParams::workload(1, SPACE, SHARE1))
            .0,
        0
    );
    assert_eq!(world.alloc(CH0, obj_a, channel::CLASS_3D_VOLTA, &[]).0, 0);
    let gid = world.node.classes.channels.group(client, COPY).unwrap().id;
    assert!(world.engine.rm_active_groups.contains(&gid));

    // Path 1: UVM unpin of sibling CH1 while CH0 still holds a live GR object.
    let tok = world
        .node
        .classes
        .channels
        .uvm_pin_native(client, CH1)
        .unwrap();
    world
        .node
        .classes
        .channels
        .uvm_unpin_with_engine(&mut world.engine, tok);
    assert!(
        world.engine.rm_active_groups.contains(&gid),
        "UVM unpin released live RM GR context when a copied group stood before the owner"
    );

    // Path 2: Deferred retirement of sibling CH1 while CH0 still holds a live GR object.
    for ch in [CH0, CH1] {
        assert_eq!(
            world
                .control(ch, channel::CMD_CHANNEL_BIND, &1u32.to_le_bytes())
                .0,
            0
        );
    }
    assert!(world
        .node
        .classes
        .channels
        .set_context_bound(client, CH1, true));
    assert_eq!(world.control(COPY, channel::CMD_SCHEDULE, &[1, 0, 0]).0, 0);
    world.engine.fail = Some(("preempt", status::TIMEOUT));
    assert_eq!(world.free(CH1), 0);
    world.engine.fail = None;
    let has_retiring = |world: &World| {
        world
            .node
            .classes
            .channels
            .channels
            .iter()
            .flatten()
            .any(|ch| ch.retire_pending && ch.gpu == GPU && ch.group_id == gid)
    };
    assert!(has_retiring(&world));
    world
        .node
        .classes
        .channels
        .recover_retired_channels(&mut world.engine, GPU);
    assert!(!has_retiring(&world));
    assert!(
        world.engine.rm_active_groups.contains(&gid),
        "deferred channel retirement released live RM GR context when a copied group stood before the owner"
    );

    // Once the live GR object is freed, the shared RM GR context is released normally.
    assert_eq!(world.free(obj_a), 0);
    assert!(!world.engine.rm_active_groups.contains(&gid));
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

/// The first channel without a share is under the copy (stock: the same statuses and shares).
#[test]
fn a_copy_makes_the_group_a_legacy_group() {
    let mut world = World::new();
    world.group(SPACE);
    assert_eq!(world.copy(TSG, COPY), 0);
    assert_eq!(world.join_in(COPY, CH1, 1, 0), 0);
    let both = [TSG, COPY].map(|group| world.share_in(group, SHARE, 0));
    assert_eq!(both, [0x51; 2]);
    assert_eq!(world.join_in(TSG, CH0, 0, 0), 0);
    assert_eq!((world.free(COPY), world.share_in(TSG, SHARE, 0)), (0, 0x51));
}

/// A share joins no group that has a channel under any handle, and its id is given back.
#[test]
fn a_share_under_a_copy_sees_the_channels_of_the_group() {
    let mut world = World::new();
    world.group(0);
    assert_eq!(world.copy(TSG, COPY), 0);
    assert_eq!(world.share_in(TSG, SHARE, 0), 0);
    assert_eq!(world.join_in(TSG, CH0, 0, SHARE), 0);
    for _ in 0..2 {
        assert_eq!(world.share_in(COPY, SHARE1, 5), 0x56);
    }
    assert_eq!(world.free(CH0), 0);
    assert_eq!(world.share_in(COPY, SHARE1, 5), 0);
}

/// No handle that a client can choose stands for "no share was made".
#[test]
fn a_share_of_the_client_can_have_the_last_handle() {
    let mut world = World::new();
    world.group(SPACE);
    assert_eq!(world.share_in(TSG, u32::MAX, 0), 0);
    // A channel under the device that fails after its group was made.
    let mut params = ChannelParams::workload(0, 0, 0);
    (params.space, params.userd) = (SPACE, SHARE1);
    assert_ne!(world.channel(DEVICE, CH0, &params).0, 0);
    assert_eq!(world.count()[1..], [1, 1, 0]);
    // The client frees the share: the group can still make its own two.
    assert_eq!(world.free(u32::MAX), 0);
    assert_eq!(world.join_in(TSG, CH0, 0, 0), 0);
}

/// Another group of the client has a share with the same id in another address space, and another
/// client has the same handle numbers.
#[test]
fn a_group_takes_only_its_own_shares_and_channels() {
    const SPACE2: u32 = 0x5c00_0060;
    const GROUP2: u32 = 0x5c00_0061;
    let mut world = World::new();
    let clients = [world.client, world.root(0x1000)];
    world.populate(clients[1]);
    for client in clients {
        world.client = client;
        let mut space = [0u8; 0x38];
        put(&mut space, 4, 0x48);
        space[0x2a] = 0x10;
        let class = vaspace::CLASS_VASPACE;
        assert_eq!(world.alloc(DEVICE, SPACE2, class, &space).0, 0);
        let directory = PageDir {
            address: 0x7_0000_0000,
            ..DIRECTORY
        };
        let classes = &mut world.node.classes;
        let set = classes.set_page_directory(client, SPACE2, Some(directory));
        assert_eq!(set, status::OK);
        let params = group_params(0, 0, ENGINE);
        let group = world.alloc(DEVICE, GROUP2, channel::CLASS_GROUP, &params);
        let params = share_params(SPACE2, 2, 0);
        let share = world.alloc(GROUP2, CH2, channel::CLASS_SHARE, &params);
        assert_eq!((group.0, share.0), (0, 0));
        world.group(0);
        assert_eq!(world.copy(TSG, COPY), 0);
        assert_eq!(world.share_in(TSG, SHARE, 0), 0);
        assert_eq!(world.share_in(COPY, SHARE1, 1), 0);
        assert_eq!(world.join_in(TSG, CH0, 0, SHARE), 0);
        assert_eq!(world.join_in(COPY, CH1, 1, SHARE1), 0);
        let made = world.node.classes.channels.channel(client, CH1).unwrap();
        let word = |offset: u32| world.engine.word(made.instance.address, offset);
        assert_eq!((word(0x2a0), word(0x2b0)), (word(0x200), word(0x200)));
    }
    assert_eq!(world.free(TSG), 0);
    let table = &world.node.classes.channels;
    let groups = clients.map(|client| table.channel(client, CH1).unwrap().group);
    assert_eq!(groups, [TSG, COPY]);
    let members = [(clients[0], TSG), (clients[1], COPY)];
    assert_eq!(
        members.map(|(client, group)| table.member_count(client, group)),
        [2, 1]
    );
}

/// The shares of two handles are in two address spaces. The subcontext table of each channel has the page directory of
/// each share at its id, also after another handle has taken the group over.
#[test]
fn each_subcontext_has_the_page_directory_of_its_own_share() {
    let mut world = World::new();
    let client = world.client;
    let mut external = [0; 0x38];
    put(&mut external, 4, vaspace::FLAG_EXTERNALLY_OWNED);
    let class = vaspace::CLASS_VASPACE;
    assert_eq!(world.alloc(DEVICE, SPACE_B, class, &external).0, 0);
    let other = PageDir {
        address: DIRECTORY.address + 0x10_0000,
        ..DIRECTORY
    };
    let classes = &mut world.node.classes;
    assert_eq!(
        classes.set_page_directory(client, SPACE_B, Some(other)),
        status::OK
    );
    world.group(0);
    assert_eq!(world.copy(TSG, COPY), 0);
    assert_eq!(world.share_in(TSG, SHARE, 0), 0);
    let params = share_params(SPACE_B, 2, 1);
    assert_eq!(
        world.alloc(COPY, SHARE1, channel::CLASS_SHARE, &params).0,
        0
    );
    assert_eq!(world.join_in(TSG, CH0, 0, SHARE), 0);
    assert_eq!(world.join_in(COPY, CH1, 1, SHARE1), 0);
    let word = |world: &World, handle: u32, offset: u32| {
        let table = &world.node.classes.channels;
        let at = table.channel(client, handle).unwrap().instance.address;
        world.engine.word(at, offset)
    };
    // The page directory that the channel itself runs on, then the entries of the ids 0 and 1.
    let own = [CH0, CH1].map(|channel| word(&world, channel, 0x200));
    assert_ne!(own[0], own[1]);
    for channel in [CH0, CH1] {
        assert_eq!([0x2a0, 0x2b0].map(|at| word(&world, channel, at)), own);
    }
    assert_eq!((world.free(TSG), world.ended()), (0, 0));
    assert_eq!(world.join_in(COPY, CH2, 2, SHARE1), 0);
    assert_eq!(word(&world, CH2, 0x200), own[1]);
    assert_eq!(word(&world, CH2, 0x2b0), own[1]);
    assert_ne!(word(&world, CH2, 0x2a0), own[0]);
}

/// The share of the other handle is in a native address space without a recorded page directory. The first channel of the
/// group has the page directory that the engine makes for that space, under either handle.
#[test]
fn a_subcontext_has_the_native_directory_of_the_share_of_another_handle() {
    const NATIVE_PDB: u64 = 0x7_fde1_2000;
    for (own, other) in [(TSG, COPY), (COPY, TSG)] {
        let mut world = World::new();
        let client = world.client;
        let mut native = [0; 0x38];
        native[0x08..0x10].copy_from_slice(&0x0100_0000_0000u64.to_le_bytes());
        native[0x28..0x30].copy_from_slice(&0x0010_0000u64.to_le_bytes());
        let class = vaspace::CLASS_VASPACE;
        assert_eq!(world.alloc(DEVICE, SPACE_B, class, &native).0, 0);
        let space = world.node.classes.space(client, SPACE_B).unwrap();
        assert!(space.native_default_root && !space.externally_owned);
        world.engine.native_pdb = Some(NATIVE_PDB);
        world.group(0);
        assert_eq!(world.copy(TSG, COPY), 0);
        assert_eq!(world.share_in(own, SHARE, 0), 0);
        let params = share_params(SPACE_B, 2, 1);
        assert_eq!(
            world.alloc(other, SHARE1, channel::CLASS_SHARE, &params).0,
            0
        );
        assert_eq!(world.join_in(own, CH0, 0, SHARE), 0);
        let made = world.node.classes.channels.channel(client, CH0).unwrap();
        let word = |offset: u32| world.engine.word(made.instance.address, offset);
        // The entry of the id 1 is valid and has the page directory of the native space.
        assert_eq!(
            word(0x2b0),
            Some((NATIVE_PDB as u32 & !0xfff) | 0xc00),
            "{own:x}"
        );
        assert_eq!(word(0x2b4), Some((NATIVE_PDB >> 32) as u32), "{own:x}");
        assert_ne!(word(0x200), word(0x2b0), "{own:x}");
    }
}

/// A running compute group with a copy that was made before the group was scheduled.
fn running_group_with_a_copy() -> (World, u32) {
    let mut world = World::new();
    world.node.gpus.props.v100_cilp = true;
    world.compute_group(TSG, SHARE);
    assert_eq!(world.join_in(TSG, CH0, 0, SHARE), 0);
    assert_eq!(world.copy(TSG, COPY), 0);
    let client = world.client;
    let table = &mut world.node.classes.channels;
    table.set_context_bound(client, CH0, true);
    assert_eq!(world.control(TSG, channel::CMD_SCHEDULE, &[1, 0, 0]).0, 0);
    world.engine.take();
    let id = world.node.classes.channels.group(client, TSG).unwrap().id;
    (world, id)
}

fn set_cilp(world: &mut World, handle: u32) -> u32 {
    let command = gpu::CMD_GR_SET_CTXSW_PREEMPTION_MODE;
    let params = preempt_params(1, handle, 0, 2);
    world.control(SUBDEVICE, command, &params).0
}

#[test]
fn a_preemption_mode_set_through_a_copy_stops_the_running_group() {
    for handle in [TSG, COPY, CH0] {
        let (mut world, id) = running_group_with_a_copy();
        assert_eq!(set_cilp(&mut world, handle), 0);
        let steps: Vec<_> = world.engine.take();
        let steps: Vec<_> = steps
            .iter()
            .map(|line| line.split(' ').next().unwrap())
            .filter(|step| ["disable", "preempt", "compute-preempt", "enable"].contains(step))
            .collect();
        assert_eq!(steps, ["disable", "preempt", "compute-preempt", "enable"]);
        assert_eq!(world.engine.preempt_modes, [(id, 2)]);
        let table = &world.node.classes.channels;
        let owner = table.group(world.client, TSG).unwrap();
        assert_eq!(owner.compute_preemption, ComputePreemptMode::Cilp);
    }
}

#[test]
fn a_preemption_mode_is_not_written_when_a_member_stays_enabled() {
    let (mut world, _) = running_group_with_a_copy();
    world.engine.fail = Some(("disable", NvStatus(0x40)));
    assert_eq!(set_cilp(&mut world, TSG), 0x40);
    assert!(world.engine.preempt_modes.is_empty());
    let log = world.engine.take();
    assert!(
        log.iter().any(|line| line.starts_with("enable ")),
        "{log:?}"
    );
}

/// A freed channel whose stop is not confirmed can still load the image of the group.
#[test]
fn a_preemption_mode_waits_for_a_retiring_channel_of_the_group() {
    let mut world = World::new();
    world.node.gpus.props.v100_cilp = true;
    world.compute_group(TSG, SHARE);
    for (channel, slot) in [(CH0, 0), (CH1, 1)] {
        assert_eq!(world.join_in(TSG, channel, slot, SHARE), 0);
        let table = &mut world.node.classes.channels;
        table.set_context_bound(world.client, channel, true);
    }
    assert_eq!(world.control(TSG, channel::CMD_SCHEDULE, &[1, 0, 0]).0, 0);
    world.engine.fail = Some(("preempt", status::TIMEOUT));
    assert_eq!(world.free(CH1), 0);
    let mode = |world: &World| {
        let table = &world.node.classes.channels;
        table.group(world.client, TSG).unwrap().compute_preemption
    };
    let before = mode(&world);

    assert_eq!(set_cilp(&mut world, TSG), status::BUSY_RETRY.0);
    assert!(world.engine.preempt_modes.is_empty());
    assert_eq!(mode(&world), before);

    world.engine.fail = None;
    assert_eq!(set_cilp(&mut world, TSG), 0);
    assert_eq!(world.engine.preempt_modes.len(), 1);
    assert_eq!(mode(&world), ComputePreemptMode::Cilp);
}

#[test]
fn a_failed_write_of_the_preemption_mode_is_reported() {
    for (failure, reply) in [
        (status::TIMEOUT, status::TIMEOUT.0),
        (status::INVALID_STATE, status::INVALID_STATE.0),
    ] {
        let (mut world, _) = running_group_with_a_copy();
        world.engine.fail = Some(("compute-preempt", failure));
        assert_eq!(set_cilp(&mut world, TSG), reply, "{failure:?}");
        let log = world.engine.take();
        assert!(
            log.iter().any(|line| line.starts_with("enable ")),
            "{log:?}"
        );

        let mut world = World::new();
        world.node.gpus.props.v100_cilp = true;
        world.compute_group(TSG, SHARE);
        world.engine.fail = Some(("compute-preempt", failure));
        assert_eq!(set_cilp(&mut world, TSG), reply, "{failure:?}");
    }
}
