//! Host tests of the handle database that do not need the oracle record.
use super::client::tests::Table;
use super::client::UserWrites;
use super::client::{ACCESS_DEBUG, ACCESS_DUP_OBJECT};
use super::control_table::ControlMethod;
use super::server::*;
use super::slab::RmAlloc;
use super::status;
use crate::resources::{self, ResourceDescriptor};
use nv_rs_abi::NvStatus;
extern crate std;
use std::vec::Vec;

/// Constructs every class, so that trees the first slice cannot build yet can be used to
/// exercise the destruction order.
struct AnyClass {
    destroyed: Vec<u32>,
}
impl Objects for AnyClass {
    fn construct(
        &mut self,
        _: &ObjectRef,
        _: &'static ResourceDescriptor,
        _: &mut [u8],
        _: &Scope,
    ) -> NvStatus {
        status::OK
    }
    fn destruct(&mut self, object: &ObjectRef) {
        self.destroyed.push(object.handle);
    }
    fn control(&mut self, _: &Caller, _: &ObjectRef, _: &ControlMethod, _: &mut [u8]) -> NvStatus {
        status::NOT_SUPPORTED
    }
}

const CALLER: Caller = Caller {
    owner: 7,
    pid: 0,
    admin: false,
    gpu_access: 0,
    pinned: false,
};
const EMPTY: Table = Table {
    probed: &[],
    attached: &[],
    imex: 0,
};

fn client<const C: usize, const R: usize, A: RmAlloc>(
    server: &mut Server<C, R, A>,
    objects: &mut impl Objects,
) -> u32 {
    let mut request = Alloc {
        root: 0,
        parent: 0,
        new: 0,
        class: 0x41,
        flags: 0,
    };
    assert_eq!(
        server.alloc(&CALLER, &mut request, false, &mut [], objects),
        status::OK
    );
    request.new
}

fn child<const C: usize, const R: usize, A: RmAlloc>(
    server: &mut Server<C, R, A>,
    objects: &mut impl Objects,
    root: u32,
    parent: u32,
    handle: u32,
    class: u32,
) -> NvStatus {
    let size = resources::parameter_size(class, true).unwrap() as usize;
    let mut params = std::vec![0u8; size];
    let mut request = Alloc {
        root,
        parent,
        new: handle,
        class,
        flags: 0,
    };
    server.alloc(&CALLER, &mut request, true, &mut params, objects)
}

/// The tree of the workload's context: device, subdevice, a VA space, a channel group with
/// a context share and two channels carrying engine objects, and memory.
fn workload_tree(server: &mut Server<4, 64>, objects: &mut impl Objects) -> (u32, Vec<Node>) {
    let root = client(server, objects);
    let nodes: Vec<Node> = [
        (root, 0x100, 0x80),
        (0x100, 0x101, 0x2080),
        (0x100, 0x110, 0x90f1),
        (0x100, 0x120, 0x40),
        (0x100, 0x121, 0x3e),
        (0x100, 0x130, 0xa06c),
        (0x130, 0x131, 0x9067),
        (0x130, 0x140, 0xc36f),
        (0x140, 0x141, 0xc3c0),
        (0x140, 0x142, 0xc3b5),
        (0x130, 0x150, 0xc36f),
        (0x150, 0x151, 0xc3b5),
        (0x100, 0x160, 0xa06c),
        (0x160, 0x161, 0xc36f),
        (0x101, 0x170, 0xc361),
    ]
    .into_iter()
    .map(|(parent, handle, class)| {
        assert_eq!(
            child(server, objects, root, parent, handle, class),
            status::OK,
            "{handle:#x}"
        );
        Node::new(parent, handle, class)
    })
    .collect();
    (root, nodes)
}

#[derive(Clone, Copy)]
struct Node {
    parent: u32,
    handle: u32,
    key: (u32, u32),
    high: bool,
}
impl Node {
    fn new(parent: u32, handle: u32, class: u32) -> Self {
        let descriptor = resources::lookup(class).unwrap();
        Self {
            parent,
            handle,
            key: (descriptor.internal_class, handle),
            high: descriptor.free_priority != 0,
        }
    }
}

/// The public algorithm written out directly: clientUpdatePendingFreeList (prepend the
/// target, then recurse into its children in child-map order and its dependants, those
/// for which `depends(dependant, object)`, in dependant-map order, with bMove) and
/// rmclientPostProcessPendingFreeList (each high-priority entry, in list order up to the
/// freed target, is updated again).
fn reference_order(
    nodes: &[Node],
    depends: &dyn Fn(u32, u32) -> bool,
    target: u32,
    target_is_client: bool,
) -> Vec<u32> {
    fn update(
        nodes: &[Node],
        depends: &dyn Fn(u32, u32) -> bool,
        list: &mut Vec<u32>,
        handle: u32,
    ) {
        list.retain(|entry| *entry != handle);
        list.insert(0, handle);
        let mut related: Vec<(bool, &Node)> = nodes
            .iter()
            .filter(|node| node.parent == handle)
            .map(|node| (false, node))
            .collect();
        related.extend(
            nodes
                .iter()
                .filter(|node| depends(node.handle, handle))
                .map(|node| (true, node)),
        );
        related.sort_by_key(|(dependant, node)| (*dependant, node.key));
        for (_, node) in related {
            update(nodes, depends, list, node.handle);
        }
    }
    let mut list = Vec::new();
    update(nodes, depends, &mut list, target);
    let snapshot = list.clone();
    for handle in snapshot {
        if handle == target {
            break;
        }
        if nodes.iter().any(|node| node.handle == handle && node.high) {
            update(nodes, depends, &mut list, handle);
        }
    }
    if target_is_client {
        list.retain(|entry| *entry != target);
    }
    list
}

#[test]
fn destruction_order_follows_the_pending_free_list() {
    for target in [0x100u32, 0x130, 0x140, 0x101, 0] {
        let mut server = std::boxed::Box::new(Server::<4, 64>::new());
        let mut objects = AnyClass {
            destroyed: Vec::new(),
        };
        let (root, nodes) = workload_tree(&mut server, &mut objects);
        let (handle, whole_client) = if target == 0 {
            (root, true)
        } else {
            (target, false)
        };
        let freed = server.free(&CALLER, root, handle, &mut objects);
        assert_eq!(freed.status, status::OK);
        assert_eq!(freed.client, whole_client);
        let mut expected = reference_order(&nodes, &|_, _| false, handle, whole_client);
        if whole_client {
            expected.push(root);
        }
        assert_eq!(objects.destroyed, expected, "target {target:#x}");
        if whole_client {
            assert_eq!((server.client_count(), server.resource_count()), (0, 0));
        } else {
            assert!(server.object(root, handle).is_none());
            assert_eq!(server.resource_count(), nodes.len() - expected.len());
        }
    }
}

/// Constructs every class and takes the dependencies from `depends(dependant, object)` (handles), of the objects of
/// class `owner` only when that is not 0. Records the destruction order and counts the questions asked.
struct Edges<F> {
    depends: F,
    owner: u32,
    asked: core::cell::Cell<usize>,
    destroyed: Vec<u32>,
}
impl<F: Fn(u32, u32) -> bool> Edges<F> {
    fn new(owner: u32, depends: F) -> Self {
        Self {
            depends,
            owner,
            asked: core::cell::Cell::new(0),
            destroyed: Vec::new(),
        }
    }
}
impl<F: Fn(u32, u32) -> bool> Objects for Edges<F> {
    fn construct(
        &mut self,
        _: &ObjectRef,
        _: &'static ResourceDescriptor,
        _: &mut [u8],
        _: &Scope,
    ) -> NvStatus {
        status::OK
    }
    fn destruct(&mut self, object: &ObjectRef) {
        self.destroyed.push(object.handle);
    }
    fn control(&mut self, _: &Caller, _: &ObjectRef, _: &ControlMethod, _: &mut [u8]) -> NvStatus {
        status::NOT_SUPPORTED
    }
    fn depends_on(&self, candidate: &ObjectRef, object: &ObjectRef) -> bool {
        self.asked.set(self.asked.get() + 1);
        (self.depends)(candidate.handle, object.handle)
    }
    fn may_have_dependants(&self, object: &ObjectRef) -> bool {
        self.owner == 0 || object.class == self.owner
    }
}

/// The workload's tree with dependencies thrown in at random (an object only depends on one allocated before it, so
/// there is no cycle): whatever is freed, the list has the public algorithm's order, entries that are moved several
/// times and dependants outside the freed subtree included.
#[test]
fn destruction_order_follows_the_pending_free_list_with_dependants() {
    for seed in 0..64u32 {
        let depends = |candidate: u32, object: u32| {
            let mix = (candidate.wrapping_mul(0x9e37_79b1) ^ object.wrapping_mul(0x85eb_ca77))
                .wrapping_add(seed)
                .wrapping_mul(0xc2b2_ae35);
            (0x100..candidate).contains(&object) && (mix >> 16) % 6 == 0
        };
        let mut targets = std::vec![0u32];
        while let Some(target) = targets.pop() {
            let mut server = std::boxed::Box::new(Server::<4, 64>::new());
            let mut objects = Edges::new(0, depends);
            let (root, nodes) = workload_tree(&mut server, &mut objects);
            let (handle, whole_client) = if target == 0 {
                targets.extend(nodes.iter().map(|node| node.handle));
                (root, true)
            } else {
                (target, false)
            };
            let freed = server.free(&CALLER, root, handle, &mut objects);
            assert_eq!(freed.status, status::OK);
            let mut expected = reference_order(&nodes, &depends, handle, whole_client);
            if whole_client {
                expected.push(root);
            }
            assert_eq!(
                objects.destroyed, expected,
                "seed {seed} target {target:#x}"
            );
        }
    }
}

/// A client with one VA space and `count` memory objects that depend on it, allocated from the highest handle down.
fn memory_client<A: RmAlloc>(
    server: &mut Server<4, 0, A>,
    objects: &mut impl Objects,
    count: u32,
) -> (u32, Vec<Node>) {
    let root = client(server, objects);
    let nodes: Vec<Node> = [(root, 0x100, 0x80), (0x100, 0x110, 0x90f1)]
        .into_iter()
        .chain((0..count).rev().map(|n| (0x100, 0x1_0000 + n * 0x11, 0x40)))
        .map(|(parent, handle, class)| {
            assert_eq!(
                child(server, objects, root, parent, handle, class),
                status::OK,
                "{handle:#x}"
            );
            Node::new(parent, handle, class)
        })
        .collect();
    (root, nodes)
}

/// Freeing a VA space that a thousand objects depend on asks each object a few times whether it does, not once for
/// every dependant found: the walk collects the dependants of an object in passes over the table that each find many.
#[test]
fn the_dependants_of_one_object_are_collected_in_a_few_passes() {
    const COUNT: u32 = 1000;
    let mut server = std::boxed::Box::new(Server::<4, 0>::new());
    let mut objects = Edges::new(0x90f1, |candidate, object| {
        object == 0x110 && candidate >= 0x1_0000
    });
    let (root, _) = memory_client(&mut server, &mut objects, COUNT);
    let live = server.resource_count();
    let freed = server.free(&CALLER, root, 0x110, &mut objects);
    assert_eq!(freed.status, status::OK);
    assert_eq!(objects.destroyed.len(), COUNT as usize + 1);
    let asked = objects.asked.get();
    assert!(asked <= 4 * live, "{asked} questions for {live} objects");
}

/// A client with far more children and dependants of one object than one pass of the walk takes along is freed in the
/// public algorithm's order, and nothing is allocated for it.
#[test]
fn a_large_client_is_freed_in_order_without_allocating() {
    let depends = |candidate: u32, object: u32| object == 0x110 && candidate >= 0x1_0000;
    for target in [0u32, 0x100, 0x110] {
        VEC_LIMIT.with(|limit| limit.set(usize::MAX));
        let mut server = std::boxed::Box::new(Server::<4, 0, LimitedAlloc>::new());
        let mut objects = Edges::new(0x90f1, depends);
        let (root, nodes) = memory_client(&mut server, &mut objects, 600);
        let (handle, whole_client) = if target == 0 {
            (root, true)
        } else {
            (target, false)
        };
        VEC_LIMIT.with(|limit| limit.set(0));
        let freed = server.free(&CALLER, root, handle, &mut objects);
        VEC_LIMIT.with(|limit| limit.set(usize::MAX));
        assert_eq!((freed.status, freed.client), (status::OK, whole_client));
        let mut expected = reference_order(&nodes, &depends, handle, whole_client);
        if whole_client {
            expected.push(root);
        }
        assert!(objects.destroyed == expected, "target {target:#x}");
    }
}

/// A chain of dependants that is longer than the walk is deep: the walk lists the freed object and what
/// depends on it, `MAX_WALK_DEPTH` objects in all, and nothing below them.
#[test]
fn the_walk_lists_nothing_below_its_last_level() {
    let handle = |n: u32| 0x1_0000 + n * 0x11;
    let mut server = std::boxed::Box::new(Server::<4, 0>::new());
    let mut objects = Edges::new(0, |candidate, object| {
        object >= handle(0) && candidate == object + 0x11
    });
    let (root, _) = memory_client(&mut server, &mut objects, 20);
    let freed = server.free(&CALLER, root, handle(0), &mut objects);
    assert_eq!(freed.status, status::OK);
    let expected: Vec<u32> = (0..u32::from(MAX_WALK_DEPTH)).rev().map(handle).collect();
    assert_eq!(objects.destroyed, expected);
}

/// What the free of a client costs by its size: `memory` has one VA space with memory objects that depend on it,
/// `channels` a third of its objects each as channels, their engine objects and memory. Timing, so not run by default:
/// `cargo test --release -p nv-rs-core client_free_cost_by_size -- --ignored --nocapture`.
#[test]
#[ignore]
fn client_free_cost_by_size() {
    for size in [1000u32, 2000, 4000, 8000, 16000] {
        let depends = |candidate: u32, object: u32| object == 0x110 && candidate >= 0x1_0000;
        let time = |channels: bool| {
            let mut server = std::boxed::Box::new(Server::<4, 0>::new());
            let mut objects = Edges::new(0x90f1, depends);
            let (memory, channels) = if channels {
                (size / 3, size / 3)
            } else {
                (size, 0)
            };
            let (root, _) = memory_client(&mut server, &mut objects, memory);
            for n in 0..channels {
                for (parent, handle, class) in [
                    (0x100, 0x100_0000 + n, 0xc36f),
                    (0x100_0000 + n, 0x200_0000 + n, 0xc3b5),
                ] {
                    assert_eq!(
                        child(&mut server, &mut objects, root, parent, handle, class),
                        status::OK
                    );
                }
            }
            let start = std::time::Instant::now();
            let freed = server.free(&CALLER, root, root, &mut objects);
            let spent = start.elapsed().as_secs_f64() * 1e3;
            assert_eq!((freed.status, server.resource_count()), (status::OK, 0));
            spent
        };
        std::println!(
            "{size:>6} objects: memory {:9.2} ms, channels {:9.2} ms",
            time(false),
            time(true)
        );
    }
}

#[test]
fn channels_and_groups_go_before_everything_else_of_a_client() {
    let mut server = std::boxed::Box::new(Server::<4, 64>::new());
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let (root, _) = workload_tree(&mut server, &mut objects);
    server.free(&CALLER, root, root, &mut objects);
    let position = |handle: u32| objects.destroyed.iter().position(|h| *h == handle).unwrap();
    // freePriority 1: 0xa06c and 0xc36f. Engine objects go with their channel.
    for early in [
        0x130, 0x140, 0x141, 0x142, 0x150, 0x151, 0x160, 0x161, 0x131,
    ] {
        for late in [0x100, 0x101, 0x110, 0x120, 0x121, 0x170] {
            assert!(position(early) < position(late), "{early:#x} {late:#x}");
        }
    }
    assert!(position(0x141) < position(0x140) && position(0x140) < position(0x130));
    assert_eq!(*objects.destroyed.last().unwrap(), root);
}

/// The channel groups and the channel without a group, in the order the free destroys them.
#[test]
fn high_priority_free_roots_are_the_topmost_groups_and_channels_in_free_order() {
    for target in [0x100u32, 0] {
        let mut server = std::boxed::Box::new(Server::<4, 64>::new());
        let mut objects = AnyClass {
            destroyed: Vec::new(),
        };
        let (root, _) = workload_tree(&mut server, &mut objects);
        // A channel directly below the device, with an engine object.
        for (parent, handle, class) in [(0x100, 0x180, 0xc36f), (0x180, 0x181, 0xc3c0)] {
            assert_eq!(
                child(&mut server, &mut objects, root, parent, handle, class),
                status::OK
            );
        }
        let handle = if target == 0 { root } else { target };
        let resources = server.resource_count();
        let roots = server
            .high_priority_free_roots(Some(CALLER.owner), root, handle, &objects)
            .to_vec();
        assert_eq!(server.resource_count(), resources);
        assert!(objects.destroyed.is_empty());

        assert_eq!(
            server.free(&CALLER, root, handle, &mut objects).status,
            status::OK
        );
        let topmost = [0x130u32, 0x160, 0x180];
        let in_free_order: Vec<u32> = objects
            .destroyed
            .iter()
            .copied()
            .filter(|h| topmost.contains(h))
            .collect();
        assert_eq!(roots.as_slice(), in_free_order, "target {target:#x}");
        assert_eq!(roots.len(), 3);
        // Each of them, with its subtree, goes before the memory and the VA space.
        let position = |h: u32| objects.destroyed.iter().position(|d| *d == h).unwrap();
        for early in [
            0x130, 0x131, 0x140, 0x141, 0x150, 0x160, 0x161, 0x180, 0x181,
        ] {
            for late in [0x110, 0x120, 0x121] {
                assert!(position(early) < position(late), "{early:#x} {late:#x}");
            }
        }
    }

    let mut server = std::boxed::Box::new(Server::<4, 64>::new());
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let (root, _) = workload_tree(&mut server, &mut objects);
    let mut count = |owner: Option<u64>, client: u32, handle: u32| {
        server
            .high_priority_free_roots(owner, client, handle, &objects)
            .len()
    };
    assert_eq!(count(None, root, 0x100), 2);
    // Another file's client: its free would be refused.
    assert_eq!(count(Some(CALLER.owner + 1), root, 0x100), 0);
    // A channel group: only what is below it is passed, and its channels have a high-priority parent.
    assert_eq!(count(None, root, 0x130), 0);
    // A subdevice (no channels below), an unknown handle, an unknown client.
    assert_eq!(count(None, root, 0x101), 0);
    assert_eq!(count(None, root, 0x999), 0);
    assert_eq!(count(None, root ^ 1, root ^ 1), 0);
}

/// The selection is not the scratch list it is found in, which every free rebuilds (a walk of that
/// list across frees read past its end): a caller that frees in this server between the roots
/// frees from a copy, and the copy still names them.
#[test]
fn high_priority_free_roots_outlive_a_free_between_them() {
    let mut server = std::boxed::Box::new(Server::<4, 64>::new());
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let (root, _) = workload_tree(&mut server, &mut objects);
    let roots = server
        .high_priority_free_roots(Some(CALLER.owner), root, 0x100, &objects)
        .to_vec();
    assert!(server.free_object(root, 0x121, &mut objects));
    assert_eq!(roots.as_slice(), [0x130, 0x160]);
    for &h in roots.as_slice() {
        assert!(server.free_object(root, h, &mut objects));
    }
    assert!(server.resource_meta(root, 0x130).is_none());
    assert!(server.resource_meta(root, 0x160).is_none());
}

#[test]
fn high_priority_free_roots_skip_invalidated_dependants() {
    // A second device's channel group depends on the first device's VA space: freeing the first
    // device invalidates the group without freeing it, so it is not passed.
    let mut server = std::boxed::Box::new(Server::<4, 64>::new());
    let mut objects = Dependant {
        dependant: 0x230,
        owner: 0x110,
        controlled: Vec::new(),
    };
    let root = client(&mut server, &mut objects);
    for (parent, handle, class) in [
        (root, 0x100, 0x80),
        (0x100, 0x110, 0x90f1),
        (0x100, 0x130, 0xa06c),
        (root, 0x200, 0x80),
        (0x200, 0x230, 0xa06c),
    ] {
        assert_eq!(
            child(&mut server, &mut objects, root, parent, handle, class),
            status::OK,
            "{handle:#x}"
        );
    }
    let mut roots = server
        .high_priority_free_roots(Some(CALLER.owner), root, root, &objects)
        .to_vec();
    roots.sort();
    // Freeing the whole client frees both groups.
    assert_eq!(roots, [0x130, 0x230]);
    let roots = server.high_priority_free_roots(Some(CALLER.owner), root, 0x100, &objects);
    assert_eq!(roots, [0x130]);
    assert_eq!(
        server.free(&CALLER, root, 0x100, &mut objects).status,
        status::OK
    );
    assert!(server.resource_meta(root, 0x230).is_some());
}

#[test]
fn closing_a_file_frees_only_its_clients() {
    let mut server = std::boxed::Box::new(Server::<4, 64>::new());
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let first = client(&mut server, &mut objects);
    let other = Caller {
        owner: 8,
        pid: 0,
        admin: false,
        gpu_access: 0,
        pinned: false,
    };
    let mut request = Alloc {
        root: 0,
        parent: 0,
        new: 0,
        class: 0x41,
        flags: 0,
    };
    assert_eq!(
        server.alloc(&other, &mut request, false, &mut [], &mut objects),
        status::OK
    );
    assert_eq!(
        child(&mut server, &mut objects, first, first, 0, 0xcb33),
        status::OK
    );
    assert_eq!(server.close_owner(7, &mut objects), 1);
    assert!(!server.client_exists(first));
    assert!(server.client_exists(request.new));
    assert_eq!(server.resource_count(), 0);
    assert_eq!(server.close_owner(7, &mut objects), 0);
}

#[test]
fn object_table_without_classes_has_only_the_client() {
    let mut server = std::boxed::Box::new(Server::<2, 4>::new());
    let mut request = Alloc {
        root: 0,
        parent: 0,
        new: 0,
        class: 0x41,
        flags: 0,
    };
    assert_eq!(
        server.alloc(&CALLER, &mut request, false, &mut [], &mut NoObjects),
        status::OK
    );
    let root = request.new;
    let mut device = Alloc {
        root,
        parent: root,
        new: 0,
        class: 0x80,
        flags: 0,
    };
    let mut params = [0u8; 56];
    assert_eq!(
        server.alloc(&CALLER, &mut device, true, &mut params, &mut NoObjects),
        status::NOT_SUPPORTED
    );
    // The handle was assigned before the constructor ran, as in the original.
    assert_eq!(device.new, RESOURCE_HANDLE_BASE);
    assert_eq!(server.resource_count(), 0);
    // A client command without a body, and a full client table.
    let control = Control {
        client: root,
        object: root,
        cmd: 0xd01,
        flags: 0,
        params_size: 12,
        pointer_nonnull: true,
    };
    assert_eq!(
        server.control_plan(&CALLER, &control),
        ControlPlan::Copy(12)
    );
    assert_eq!(
        server.control(
            &CALLER,
            &control,
            &mut [0; 12],
            &EMPTY,
            &mut NoObjects,
            &mut UserWrites::default()
        ),
        status::NOT_SUPPORTED
    );
    let mut second = request;
    second.new = 0;
    assert_eq!(
        server.alloc(&CALLER, &mut second, false, &mut [], &mut NoObjects),
        status::OK
    );
    let mut third = request;
    third.new = 0;
    assert_eq!(
        server.alloc(&CALLER, &mut third, false, &mut [], &mut NoObjects),
        status::INSUFFICIENT_RESOURCES
    );
}

#[test]
fn control_table_lookup() {
    let probed = control_info(0x214).unwrap();
    assert_eq!(
        (probed.param_size, probed.flags, probed.handler),
        (384, 0x109, 19633)
    );
    assert_eq!(control_info(0x20800102).unwrap().param_size, 564);
    assert!(control_info(0x2ff).is_none());
    assert!(control_info(0x101).is_none());
    assert!(is_null_command(0x20800000) && !is_null_command(0x101));
}

/// Constructs every class, makes `dependant` depend on `owner` (so freeing `owner`
/// invalidates `dependant` without freeing it) and records which objects reach `control`.
struct Dependant {
    dependant: u32,
    owner: u32,
    controlled: Vec<u32>,
}
impl Objects for Dependant {
    fn construct(
        &mut self,
        _: &ObjectRef,
        _: &'static ResourceDescriptor,
        _: &mut [u8],
        _: &Scope,
    ) -> NvStatus {
        status::OK
    }
    fn destruct(&mut self, _: &ObjectRef) {}
    fn control(
        &mut self,
        _: &Caller,
        object: &ObjectRef,
        _: &ControlMethod,
        _: &mut [u8],
    ) -> NvStatus {
        self.controlled.push(object.handle);
        status::OK
    }
    fn depends_on(&self, candidate: &ObjectRef, object: &ObjectRef) -> bool {
        candidate.handle == self.dependant && object.handle == self.owner
    }
}

#[test]
fn control_target_reports_missing_then_lost_before_dispatch() {
    const DEVICE: u32 = 0x100;
    const SUBDEVICE: u32 = 0x101;
    const SPACE: u32 = 0x110;
    // A command the subdevice class exports, with 564-byte parameters.
    const CMD: u32 = 0x2080_0102;
    let mut server = std::boxed::Box::new(Server::<4, 64>::new());
    let mut objects = Dependant {
        dependant: SUBDEVICE,
        owner: SPACE,
        controlled: Vec::new(),
    };
    let mut request = Alloc {
        root: 0,
        parent: 0,
        new: 0,
        class: 0x41,
        flags: 0,
    };
    assert_eq!(
        server.alloc(&CALLER, &mut request, false, &mut [], &mut objects),
        status::OK
    );
    let root = request.new;
    for (parent, handle, class) in [
        (root, DEVICE, 0x80),
        (DEVICE, SUBDEVICE, 0x2080),
        (DEVICE, SPACE, 0x90f1),
    ] {
        let size = resources::parameter_size(class, true).unwrap() as usize;
        let mut params = std::vec![0u8; size];
        let mut alloc = Alloc {
            root,
            parent,
            new: handle,
            class,
            flags: 0,
        };
        assert_eq!(
            server.alloc(&CALLER, &mut alloc, true, &mut params, &mut objects),
            status::OK,
            "{handle:#x}"
        );
    }
    let control = |server: &mut Server<4, 64>, objects: &mut Dependant, object: u32| {
        let request = Control {
            client: root,
            object,
            cmd: CMD,
            flags: 0,
            params_size: 564,
            pointer_nonnull: true,
        };
        server.control(
            &CALLER,
            &request,
            &mut [0; 564],
            &EMPTY,
            objects,
            &mut UserWrites::default(),
        )
    };
    // A live object reaches the class; an unknown handle does not.
    assert_eq!(control(&mut server, &mut objects, SUBDEVICE), status::OK);
    assert_eq!(
        control(&mut server, &mut objects, 0xcafe_0001),
        status::OBJECT_NOT_FOUND
    );
    // The client's root passes the lookup and fails only at the method lookup.
    assert_eq!(
        control(&mut server, &mut objects, root),
        status::NOT_SUPPORTED
    );
    // Freeing the space invalidates its dependant, which keeps its handle but is lost.
    assert_eq!(
        server.free(&CALLER, root, SPACE, &mut objects).status,
        status::OK
    );
    assert!(server.object(root, SUBDEVICE).is_some());
    assert_eq!(
        control(&mut server, &mut objects, SUBDEVICE),
        status::RESOURCE_LOST
    );
    assert_eq!(
        control(&mut server, &mut objects, SPACE),
        status::OBJECT_NOT_FOUND
    );
    assert_eq!(objects.controlled, [SUBDEVICE]);
}

fn client_for<const C: usize, const R: usize>(
    server: &mut Server<C, R>,
    objects: &mut AnyClass,
    caller: &Caller,
) -> u32 {
    let mut request = Alloc {
        root: 0,
        parent: 0,
        new: 0,
        class: 0x41,
        flags: 0,
    };
    assert_eq!(
        server.alloc(caller, &mut request, false, &mut [], objects),
        status::OK
    );
    request.new
}

fn marked_client_pids<const C: usize, const R: usize>(
    server: &mut Server<C, R>,
    handles: &[u32],
) -> Vec<u32> {
    for &handle in handles {
        server.mark_pid_client(handle, None);
    }
    let mut params = std::vec![0xa5; super::pid_info::GET_PIDS_PARAMS];
    server.finish_pid_query(&mut params, |pid| pid);
    let count = crate::le::idx::u32(&params, 8) as usize;
    assert!(params[12 + 4 * count..].iter().all(|&b| b == 0xa5));
    (0..count)
        .map(|i| crate::le::idx::u32(&params, 12 + 4 * i))
        .collect()
}

#[test]
fn get_pids_follows_client_creation_across_slot_and_handle_reuse() {
    let mut server = Server::<4, 64>::new();
    let add = |server: &mut Server<4, 64>, handle, pid| {
        let who = Caller { pid, ..CALLER };
        assert_eq!(
            alloc_as(server, &mut NoObjects, &who, (handle, 0, 0, 0x41), &mut []),
            (status::OK, handle)
        );
    };
    let [a, b, c, d] = [0xc1d0_0040, 0xc1d0_0030, 0xc1d0_0020, 0xc1d0_0010];
    for (handle, pid) in [(a, 40), (b, 10), (c, 30), (d, 20)] {
        add(&mut server, handle, pid);
    }
    // With all four slots in use, the replacement takes the middle slot and the old
    // handle, but joins the end of the list and inherits no pending match.
    server.mark_pid_client(b, None);
    assert!(server.free_client_by_handle(b, &mut NoObjects));
    add(&mut server, b, 50);
    assert_eq!(marked_client_pids(&mut server, &[d, a, c]), [40, 30, 20]);
    assert_eq!(
        marked_client_pids(&mut server, &[b, c, a, d, b]),
        [40, 30, 20, 50]
    );

    // Remove the head and tail, then append again.
    assert!(server.free_client_by_handle(a, &mut NoObjects));
    assert!(server.free_client_by_handle(b, &mut NoObjects));
    add(&mut server, a, 60);
    assert_eq!(marked_client_pids(&mut server, &[a, d, c]), [30, 20, 60]);
    assert_eq!(server.close_owner(CALLER.owner, &mut NoObjects), 3);
    assert!(marked_client_pids(&mut server, &[]).is_empty());
    add(&mut server, d, 70);
    assert_eq!(marked_client_pids(&mut server, &[d]), [70]);
    assert!(server.free_client_by_handle(d, &mut NoObjects));
    add(&mut server, b, 80);
    assert_eq!(marked_client_pids(&mut server, &[b]), [80]);
}

#[test]
fn get_pids_clears_matches_beyond_the_result_limit() {
    let mut server = Server::<0, 0>::new();
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let limit = super::pid_info::GET_PIDS_MAX as u32;
    let mut handles: Vec<_> = (1..=limit + 1)
        .map(|pid| client_for(&mut server, &mut objects, &Caller { pid, ..CALLER }))
        .collect();
    handles.reverse();
    assert_eq!(
        marked_client_pids(&mut server, &handles),
        (1..=limit).collect::<Vec<_>>()
    );
    assert!(marked_client_pids(&mut server, &[]).is_empty());
    assert_eq!(marked_client_pids(&mut server, &handles[..1]), [limit + 1]);
}

fn escape_top(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[test]
fn gsp_forwarding_needs_the_callers_own_client() {
    let mut node = std::boxed::Box::new(super::node::ControlNode::<4, 16>::new());
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let other = Caller { owner: 8, ..CALLER };
    let mine = client_for(&mut node.server, &mut objects, &CALLER);
    let theirs = client_for(&mut node.server, &mut objects, &other);
    // NV_ESC_RM_CONTROL: hClient, hObject, cmd, flags, params, params_size, status.
    let control = |client: u32| escape_top(&[client, 0xcaf0_0001, 0x2080_0102, 0, 0, 0, 0, 0]);
    assert!(node.gsp_forward_allowed(&CALLER, 0x2a, &control(mine)));
    assert!(!node.gsp_forward_allowed(&CALLER, 0x2a, &control(theirs)));
    assert!(!node.gsp_forward_allowed(&CALLER, 0x2a, &control(0xdead_beef)));
    // An administrator still has to come through the client's own file to skip execute_full.
    let admin = Caller {
        admin: true,
        ..CALLER
    };
    assert!(!node.gsp_forward_allowed(&admin, 0x2a, &control(theirs)));
    // Stock's CPU-RM asks GSP-RM for its RC error list only for an administrator or, with MIG in use, a client with
    // the MIG monitor capability. This route does not know the MIG state, so only an administrator passes here.
    for cmd in [0x2080_2205, 0x2080_2213] {
        let top = escape_top(&[mine, 0xcaf0_0001, cmd, 0, 0, 0, 0, 0]);
        assert!(!node.gsp_forward_allowed(&CALLER, 0x2a, &top));
        assert!(node.gsp_forward_allowed(&admin, 0x2a, &top));
    }
    for escape in [0x29, 0x2b, 0x57] {
        let top = escape_top(&[theirs, theirs, 0x1000, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(!node.gsp_forward_allowed(&CALLER, escape, &top));
    }
    assert!(!node.gsp_forward_allowed(&CALLER, 0x2a, &[0u8; 3]));
}

#[test]
fn gsp_dup_forwarding_follows_the_dup_share_policy() {
    let mut node = std::boxed::Box::new(super::node::ControlNode::<4, 16>::new());
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let caller = Caller { pid: 100, ..CALLER };
    let other = Caller {
        owner: 8,
        pid: 200,
        ..CALLER
    };
    let mine = client_for(&mut node.server, &mut objects, &caller);
    let theirs = client_for(&mut node.server, &mut objects, &other);
    // NV_ESC_RM_DUP_OBJECT: hClient, hParent, hObject, hClientSrc, hObjectSrc, flags, status.
    let dup = |src_client: u32, src_object: u32| {
        escape_top(&[mine, mine, 0, src_client, src_object, 0, 0])
    };
    // Source in the caller's own client, or from the same process.
    assert!(node.gsp_forward_allowed(&caller, 0x34, &dup(mine, 0x1234)));
    let same_pid = Caller {
        owner: 9,
        pid: 200,
        ..CALLER
    };
    let third = client_for(&mut node.server, &mut objects, &same_pid);
    let mut top = dup(theirs, 0x1234);
    top[..4].copy_from_slice(&third.to_le_bytes());
    top[4..8].copy_from_slice(&third.to_le_bytes());
    assert!(node.gsp_forward_allowed(&same_pid, 0x34, &top));
    // Another process's client is refused unless the caller is an administrator or the
    // object was shared with NV_ESC_RM_SHARE.
    assert!(!node.gsp_forward_allowed(&caller, 0x34, &dup(theirs, 0x1234)));
    let admin = Caller {
        admin: true,
        ..caller
    };
    assert!(node.gsp_forward_allowed(&admin, 0x34, &dup(theirs, 0x1234)));
    let shared = 0xcb33_0001;
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let size = resources::parameter_size(0xcb33, true).unwrap() as usize;
    let mut params = std::vec![0u8; size];
    let mut request = Alloc {
        root: theirs,
        parent: theirs,
        new: shared,
        class: 0xcb33,
        flags: 0,
    };
    assert_eq!(
        node.server
            .alloc(&other, &mut request, true, &mut params, &mut objects),
        status::OK
    );
    assert!(!node.gsp_forward_allowed(&caller, 0x34, &dup(theirs, shared)));
    // RS_SHARE_TYPE_PID names no process: whatever its target, it shares with the owner's own process only
    // (`cliresShareCallback_IMPL`), so the caller's process stays refused
    assert_eq!(
        node.server
            .share_resource(&other, theirs, shared, 100, 4, 0, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(!node.gsp_forward_allowed(&caller, 0x34, &dup(theirs, shared)));
    assert_eq!(
        node.server
            .share_resource(&other, theirs, shared, 0, 1, 0, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(node.gsp_forward_allowed(&caller, 0x34, &dup(theirs, shared)));
    // Too short to carry the source handles.
    assert!(!node.gsp_forward_allowed(&caller, 0x34, &dup(theirs, shared)[..16]));
}

#[test]
fn a_client_share_lets_only_the_named_client_dup() {
    let mut node = std::boxed::Box::new(super::node::ControlNode::<4, 16>::new());
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let caller = Caller { pid: 100, ..CALLER };
    let other = Caller {
        owner: 8,
        pid: 200,
        ..CALLER
    };
    let mine = client_for(&mut node.server, &mut objects, &caller);
    let second = client_for(&mut node.server, &mut objects, &caller);
    let theirs = client_for(&mut node.server, &mut objects, &other);
    let dup = |dst: u32| escape_top(&[dst, dst, 0, theirs, 0xcb33_0001, 0, 0]);
    let size = resources::parameter_size(0xcb33, true).unwrap() as usize;
    let mut params = std::vec![0u8; size];
    let mut request = Alloc {
        root: theirs,
        parent: theirs,
        new: 0xcb33_0001,
        class: 0xcb33,
        flags: 0,
    };
    assert_eq!(
        node.server
            .alloc(&other, &mut request, true, &mut params, &mut objects),
        status::OK
    );
    // RS_SHARE_TYPE_CLIENT (3) names a live client; a handle that is no client is refused.
    assert_eq!(
        node.server.share_resource(
            &other,
            theirs,
            0xcb33_0001,
            0xc1d0_7777,
            3,
            0,
            ACCESS_DUP_OBJECT
        ),
        status::INVALID_OBJECT_HANDLE
    );
    assert!(!node.gsp_forward_allowed(&caller, 0x34, &dup(mine)));
    assert_eq!(
        node.server
            .share_resource(&other, theirs, 0xcb33_0001, mine, 3, 0, ACCESS_DUP_OBJECT),
        status::OK
    );
    // Only the named client may dup it, not another client of the same process.
    assert!(node.gsp_forward_allowed(&caller, 0x34, &dup(mine)));
    assert!(!node.gsp_forward_allowed(&caller, 0x34, &dup(second)));
    // With no destination client named (modeset's requester check), a CLIENT policy admits no one.
    assert!(!node.server.may_dup_from(&caller, 0, theirs, 0xcb33_0001));
    // A revoke withdraws it.
    assert_eq!(
        node.server
            .share_resource(&other, theirs, 0xcb33_0001, mine, 3, 1, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(!node.gsp_forward_allowed(&caller, 0x34, &dup(mine)));
}
#[test]
fn may_share_follows_the_dup_share_policy() {
    let mut server = std::boxed::Box::new(Server::<4, 64>::new());
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let creator = Caller {
        pid: 4242,
        ..CALLER
    };
    let mut request = Alloc {
        root: 0,
        parent: 0,
        new: 0,
        class: 0x41,
        flags: 0,
    };
    assert_eq!(
        server.alloc(&creator, &mut request, false, &mut [], &mut objects),
        status::OK
    );
    let root = request.new;
    assert_eq!(
        child(&mut server, &mut objects, root, root, 0x200, 0xcb33),
        status::OK
    );
    let stranger = Caller {
        owner: 8,
        pid: 99,
        ..CALLER
    };
    // owner, same process, admin
    assert_eq!(server.may_share(&CALLER, root, 0x200), Ok(()));
    let same_pid = Caller {
        pid: 4242,
        ..stranger
    };
    assert_eq!(server.may_share(&same_pid, root, 0x200), Ok(()));
    let admin = Caller {
        admin: true,
        ..stranger
    };
    assert_eq!(server.may_share(&admin, root, 0x200), Ok(()));
    // anyone else is refused; a missing object is reported first
    assert_eq!(
        server.may_share(&stranger, root, 0x200),
        Err(status::INSUFFICIENT_PERMISSIONS)
    );
    assert_eq!(
        server.may_share(&stranger, root, 0x201),
        Err(status::OBJECT_NOT_FOUND)
    );
    let pid_zero = Caller { pid: 0, ..stranger };
    assert_eq!(
        server.may_share(&pid_zero, root, 0x200),
        Err(status::INSUFFICIENT_PERMISSIONS)
    );
    // NV_ESC_RM_SHARE (rs_access.h: action 0 = share, NVBIT(0) = revoke; type 1 = ALL, 4 = PID)
    // a PID policy whose target is the stranger's PID, then to everyone, then revoked: the PID policy shares only
    // with the owner's own process, its target is never read (`cliresShareCallback_IMPL`)
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, 99, 4, 0, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert_eq!(
        server.may_share(&stranger, root, 0x200),
        Err(status::INSUFFICIENT_PERMISSIONS)
    );
    assert_eq!(
        server.may_share(
            &Caller {
                pid: 100,
                ..stranger
            },
            root,
            0x200
        ),
        Err(status::INSUFFICIENT_PERMISSIONS)
    );
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, 0, 1, 0, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert_eq!(
        server.may_share(
            &Caller {
                pid: 100,
                ..stranger
            },
            root,
            0x200
        ),
        Ok(())
    );
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, 0, 1, 1, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert_eq!(
        server.may_share(&stranger, root, 0x200),
        Err(status::INSUFFICIENT_PERMISSIONS)
    );
    // An invalid action is refused and changes nothing; a PID policy takes any
    // target, 0 included, and grants no other process.
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, 0, 1, 8, ACCESS_DUP_OBJECT),
        status::INVALID_ARGUMENT
    );
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, 0, 4, 0, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert_eq!(
        server.may_share(&stranger, root, 0x200),
        Err(status::INSUFFICIENT_PERMISSIONS)
    );
    // a type of RS_SHARE_TYPE_MAX (8) or above is refused (`serverShareResourceAccess`)
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, 0, 99, 0, ACCESS_DUP_OBJECT),
        status::INVALID_ARGUMENT
    );
    // a composed REQUIRE (0x6) withholds the list's grants from a caller it does not match: a PID requirement admits
    // only the owner's process; a composed REQUIRE revoke (0x7) takes it out again. COMPOSE (0x4, 0x5) adds and
    // revokes policies, RS_SHARE_TYPE_CLIENT (3) included.
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, 0, 1, 0, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert_eq!(server.may_share(&stranger, root, 0x200), Ok(()));
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, 99, 4, 6, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert_eq!(
        server.may_share(&stranger, root, 0x200),
        Err(status::INSUFFICIENT_PERMISSIONS)
    );
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, 99, 4, 7, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, 0, 99, 1, ACCESS_DUP_OBJECT),
        status::INVALID_ARGUMENT
    );
    assert_eq!(server.may_share(&stranger, root, 0x200), Ok(()));
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, 0, 1, 1, ACCESS_DUP_OBJECT),
        status::OK
    );
    // Sharing to a nonexistent client is refused.
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, 0xc1d0_9999, 3, 4, ACCESS_DUP_OBJECT),
        status::INVALID_OBJECT_HANDLE
    );
    // Allocate destination client 0xc1d0_9999 owned by `stranger`.
    let mut dst_req = Alloc {
        root: 0xc1d0_9999,
        parent: 0,
        new: 0,
        class: 0x41,
        flags: 0,
    };
    assert_eq!(
        server.alloc(&stranger, &mut dst_req, false, &mut [], &mut objects),
        status::OK
    );
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, 0xc1d0_9999, 3, 4, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, 0xc1d0_9999, root, 0x200));
    assert!(!server.may_dup_from(&stranger, 0xc1d0_8888, root, 0x200));
    // Freeing 0xc1d0_9999 removes incoming CLIENT grants so handle reuse cannot inherit them.
    assert!(server.free_client_by_handle(0xc1d0_9999, &mut objects));
    assert_eq!(
        server.alloc(&stranger, &mut dst_req, false, &mut [], &mut objects),
        status::OK
    );
    assert!(!server.may_dup_from(&stranger, 0xc1d0_9999, root, 0x200));
    // Re-grant and revoke via COMPOSE|REVOKE (5).
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, 0xc1d0_9999, 3, 4, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, 0xc1d0_9999, root, 0x200));
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, 0xc1d0_9999, 3, 5, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(!server.may_dup_from(&stranger, 0xc1d0_9999, root, 0x200));
    // Composed PID grants keep no PIDs: a process that later holds a PID named in one is not shared with.
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, 99, 4, 4, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, 100, 4, 4, ACCESS_DUP_OBJECT),
        status::OK
    );
    for pid in [99, 100] {
        assert_eq!(
            server.may_share(&Caller { pid, ..stranger }, root, 0x200),
            Err(status::INSUFFICIENT_PERMISSIONS)
        );
    }
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, 99, 4, 5, ACCESS_DUP_OBJECT),
        status::OK
    );
    // Inherited CLIENT share policy honors access_mask revocation and client teardown. 0x200's own list is modified,
    // so it no longer inherits: a sibling that never shared answers with the client's list.
    assert_eq!(
        child(&mut server, &mut objects, root, root, 0x201, 0xcb33),
        status::OK
    );
    let set_share =
        |srv: &mut Server<4, 64>, objs: &mut AnyClass, target: u32, mask: u32, action: u8| {
            let mut p = [0u8; 12];
            p[0..4].copy_from_slice(&target.to_le_bytes());
            p[4..8].copy_from_slice(&mask.to_le_bytes());
            p[8..10].copy_from_slice(&3u16.to_le_bytes());
            p[10] = action;
            srv.control(
                &CALLER,
                &Control {
                    client: root,
                    object: root,
                    cmd: 0xd04,
                    flags: 0,
                    params_size: 12,
                    pointer_nonnull: true,
                },
                &mut p,
                &EMPTY,
                objs,
                &mut UserWrites::default(),
            )
        };
    assert_eq!(
        set_share(&mut server, &mut objects, 0xc1d0_8888, 0xffff_ffff, 4),
        status::INVALID_OBJECT_HANDLE
    );
    assert!(!server.may_dup_from(&stranger, 0xc1d0_8888, root, 0x201));
    assert_eq!(
        set_share(&mut server, &mut objects, 0xc1d0_9999, 0xffff_ffff, 4),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, 0xc1d0_9999, root, 0x201));
    assert_eq!(
        set_share(&mut server, &mut objects, 0xc1d0_9999, 0xffff_ffff, 5),
        status::OK
    );
    assert!(!server.may_dup_from(&stranger, 0xc1d0_9999, root, 0x201));
    assert_eq!(
        set_share(&mut server, &mut objects, 0xc1d0_9999, 1, 4),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, 0xc1d0_9999, root, 0x201));
    assert!(server.free_client_by_handle(0xc1d0_9999, &mut objects));
    assert_eq!(
        server.alloc(&stranger, &mut dst_req, false, &mut [], &mut objects),
        status::OK
    );
    assert!(!server.may_dup_from(&stranger, 0xc1d0_9999, root, 0x201));
    // RS_SHARE_TYPE_SMC_PARTITION (5) is not a PID share: without MIG it grants what a GPU policy does, a dup under
    // the source's device (gpu_resource.c:190-198), and `may_share` has no destination parent
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, 7, 5, 0, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert_eq!(
        server.may_share(&stranger, root, 0x200),
        Err(status::INSUFFICIENT_PERMISSIONS)
    );
}

/// Controls a Turing-Blackwell GPU answers in nvdriver's own server although the object is
/// mirrored in GSP-RM. 0x20800195 (GET_COMPUTE_POLICY_CONFIG) is a CPU-RM control in 580.178.04
/// (flags 0x10b, no ROUTE_TO_PHYSICAL); GSP-RM answered it with 0x57 on an A100 and cuInit
/// returned 100.
#[test]
fn host_controls_stay_local_across_gsp_session_abis() {
    for cmd in [
        0x0080_1308,
        0x0080_1401,
        0x0080_1402,
        0x0080_180d,
        0x2080_183c,
        0x2080_0195,
        0x2080_01a3,
    ] {
        assert!(gsp_host_side_control(cmd), "{cmd:#x}");
    }
    let flags = control_info(0x2080_0195).unwrap().flags;
    assert_eq!(flags & 0x40, 0, "no ROUTE_TO_PHYSICAL");
    let fabric_flags = control_info(0x2080_01a3).unwrap().flags;
    assert_eq!(
        fabric_flags & 0x40,
        0,
        "0x208001a3 has no ROUTE_TO_PHYSICAL"
    );
    // DMA_GET_CAPS is a CPU-RM control too (`_nv022162rm`): stock answers 0x19 on AD106M, GSP-RM 0x18
    assert_eq!(control_info(0x0080_180d).unwrap().flags & 0x40, 0);
    assert_eq!(control_info(0x2080_8165).unwrap().flags & 0x40, 0x40);
    assert!(!gsp_host_side_control(0x2080_8165));
    assert!(!gsp_host_side_control(0x2080_1303));
    assert!(!gsp_host_side_control(0x90e6_0102));

    // The GSP-RM escape fallback must never forward host-side 0x2a controls (including 0x2080_01a3)
    // when an active GSP session exists; short (< 12 B) buffers stay governed by ownership alone.
    let mut node = std::boxed::Box::new(super::node::ControlNode::<4, 16>::new());
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let mine = client_for(&mut node.server, &mut objects, &CALLER);
    for host_cmd in GSP_HOST_SIDE_CONTROLS {
        let top = escape_top(&[mine, 0xcaf0_0001, host_cmd, 0, 0, 0, 0, 0]);
        assert!(
            !node.gsp_forward_allowed(&CALLER, 0x2a, &top),
            "host-side cmd {host_cmd:#x} must not forward to GSP-RM"
        );
    }
    let normal_top = escape_top(&[mine, 0xcaf0_0001, 0x2080_0102, 0, 0, 0, 0, 0]);
    assert!(node.gsp_forward_allowed(&CALLER, 0x2a, &normal_top));
    let route_to_physical_top = escape_top(&[mine, 0xcaf0_0001, 0x2080_8165, 0, 0, 0, 0, 0]);
    assert!(node.gsp_forward_allowed(&CALLER, 0x2a, &route_to_physical_top));
    assert!(escape_forwards_flat(
        GspAbiVersion::R580,
        0x2a,
        &route_to_physical_top
    ));
    let short_top = escape_top(&[mine, 0xcaf0_0001]);
    assert!(node.gsp_forward_allowed(&CALLER, 0x2a, &short_top));

    // Under Gmc every host-side control stays host-only, and GSS-legacy 0x2080_8165 (bit 15 set,
    // ROUTE_TO_PHYSICAL in 580.178.04) forwards to GSP-RM. Both forwarder checks (ioctl ownership and
    // the flat check the modeset escape also takes) must agree.
    use crate::gpu::{gsp_pointer_controls::escape_forwards_flat, gsp_rpc::GspAbiVersion};
    use crate::rmapi::abi::{self, Abi};
    abi::set_thread_override(Some(Abi::Gmc));
    let got = GSP_HOST_SIDE_CONTROLS.map(|cmd| {
        let top = escape_top(&[mine, 0xcaf0_0001, cmd, 0, 0, 0, 0, 0]);
        (
            cmd,
            node.gsp_forward_allowed(&CALLER, 0x2a, &top),
            escape_forwards_flat(GspAbiVersion::R580, 0x2a, &top),
        )
    });
    let gss_legacy_top = escape_top(&[mine, 0xcaf0_0001, 0x2080_8165, 0, 0, 0, 0, 0]);
    let gss_legacy = (
        node.gsp_forward_allowed(&CALLER, 0x2a, &gss_legacy_top),
        escape_forwards_flat(GspAbiVersion::R580, 0x2a, &gss_legacy_top),
    );
    abi::set_thread_override(None);
    for (cmd, allowed, flat) in got {
        assert!(!allowed, "{cmd:#x} gsp_forward_allowed");
        assert_eq!(flat, allowed, "{cmd:#x} escape_forwards_flat");
    }
    assert_eq!(
        gss_legacy,
        (true, true),
        "0x2080_8165 under Gmc must forward to GSP-RM"
    );
}

/// A user may not take a client handle the driver uses outside this server.
/// Stock registers its internal clients in its one server, so the same request gets
/// INSERT_DUPLICATE_NAME there.
#[test]
fn internal_client_handles_are_reserved() {
    let mut server = std::boxed::Box::new(Server::<8, 64>::new());
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let alloc = |server: &mut Server<8, 64>, objects: &mut AnyClass, root: u32| {
        let mut request = Alloc {
            root,
            parent: 0,
            new: 0,
            class: 0x41,
            flags: 0,
        };
        let st = server.alloc(&CALLER, &mut request, false, &mut [], objects);
        (st, request.new)
    };
    for reserved in [
        INTERNAL_CLIENT_GOLDEN,
        INTERNAL_CLIENT_MODESET_VRAM,
        INTERNAL_CLIENT_HMM_VRAM,
    ] {
        assert_eq!(
            alloc(&mut server, &mut objects, reserved).0,
            status::INSERT_DUPLICATE_NAME,
            "user took internal client {reserved:#x}"
        );
        assert!(!server.client_exists(reserved));
        // the generator never hands one out either
        assert_ne!(
            reserved & !CLIENT_INDEX_MASK,
            CLIENT_HANDLE_BASE,
            "internal client {reserved:#x} is in the generated range"
        );
    }
    // the rest of the stock internal base and generated handles still work (oracle parity)
    assert_eq!(alloc(&mut server, &mut objects, 0xc1e0_0000).0, status::OK);
    let (st, generated) = alloc(&mut server, &mut objects, 0);
    assert_eq!(st, status::OK);
    assert_eq!(generated & !CLIENT_INDEX_MASK, CLIENT_HANDLE_BASE);
}

/// Counts the controls that reach the object layer.
struct Reached(u32);
impl Objects for Reached {
    fn construct(
        &mut self,
        _: &ObjectRef,
        _: &'static ResourceDescriptor,
        _: &mut [u8],
        _: &Scope,
    ) -> NvStatus {
        status::OK
    }
    fn destruct(&mut self, _: &ObjectRef) {}
    fn control(&mut self, _: &Caller, _: &ObjectRef, _: &ControlMethod, _: &mut [u8]) -> NvStatus {
        self.0 += 1;
        status::OK
    }
}

fn alloc_as<O: Objects>(
    server: &mut Server<4, 64>,
    objects: &mut O,
    who: &Caller,
    (root, parent, handle, class): (u32, u32, u32, u32),
    params: &mut [u8],
) -> (NvStatus, u32) {
    let mut request = Alloc {
        root,
        parent,
        new: handle,
        class,
        flags: 0,
    };
    let pointer = !params.is_empty();
    let st = server.alloc(who, &mut request, pointer, params, objects);
    (st, request.new)
}

/// A client of `who` with device 0x100 and subdevice 0x101.
fn subdevice_tree<O: Objects>(server: &mut Server<4, 64>, objects: &mut O, who: &Caller) -> u32 {
    let (st, root) = alloc_as(server, objects, who, (0, 0, 0, 0x41), &mut []);
    assert_eq!(st, status::OK);
    for (parent, handle, class) in [(root, 0x100, 0x80), (0x100, 0x101, 0x2080)] {
        let size = resources::parameter_size(class, true).unwrap() as usize;
        let mut params = std::vec![0u8; size];
        let (st, _) = alloc_as(
            server,
            objects,
            who,
            (root, parent, handle, class),
            &mut params,
        );
        assert_eq!(st, status::OK, "{handle:#x}");
    }
    root
}

fn subdevice_control<O: Objects>(
    server: &mut Server<4, 64>,
    objects: &mut O,
    who: &Caller,
    root: u32,
    cmd: u32,
    size: usize,
) -> NvStatus {
    subdevice_control_bytes(server, objects, who, root, (cmd, size, true), 0).0
}

/// One control of `who` on subdevice 0x101 with `size` bytes filled with `fill`, at a non-NULL pointer when `pointer`:
/// the status and the bytes left behind.
fn subdevice_control_bytes<O: Objects>(
    server: &mut Server<4, 64>,
    objects: &mut O,
    who: &Caller,
    root: u32,
    (cmd, size, pointer): (u32, usize, bool),
    fill: u8,
) -> (NvStatus, Vec<u8>) {
    let control = Control {
        client: root,
        object: 0x101,
        cmd,
        flags: 0,
        params_size: size as u32,
        pointer_nonnull: pointer,
    };
    let mut params = std::vec![fill; size];
    let st = server.control(
        who,
        &control,
        &mut params,
        &EMPTY,
        objects,
        &mut UserWrites::default(),
    );
    (st, params)
}

// The native control path applies the RMCTRL flags (`rmControlValidateClientPrivilegeAccess`):
// 0x2080012b PROMOTE_CTX is PRIVILEGED (0x10244) and 0x2080012c EVICT_CTX is kernel-only (0x1c240).
#[test]
fn native_control_refuses_privileged_and_kernel_only_controls_to_users() {
    let mut server = Server::<4, 64>::new();
    let mut objects = Reached(0);
    let root = subdevice_tree(&mut server, &mut objects, &CALLER);
    for (cmd, size) in [(0x2080_012b, 560), (0x2080_012c, 20)] {
        assert_eq!(
            subdevice_control(&mut server, &mut objects, &CALLER, root, cmd, size),
            status::INSUFFICIENT_PERMISSIONS,
            "{cmd:#x}"
        );
    }
    assert_eq!(objects.0, 0, "no refused control reaches the object layer");
}

#[test]
fn native_control_returns_not_supported_for_an_internal_method() {
    let mut server = Server::<4, 64>::new();
    let mut objects = Reached(0);
    let root = subdevice_tree(&mut server, &mut objects, &CALLER);
    // This method's only flag is INTERNAL (0x80).
    assert_eq!(
        subdevice_control(&mut server, &mut objects, &CALLER, root, 0x2080_0a02, 16),
        status::NOT_SUPPORTED
    );
}

// NV2080_CTRL_CMD_INTERNAL_DISPLAY_GET_STATIC_INFO (0x20800a01, 36 B in 580.178.04),
// NV2080_CTRL_CMD_INTERNAL_DISPLAY_GET_IP_VERSION (0x20800a4b, 4 B) and
// NV2080_CTRL_CMD_INTERNAL_DISPLAY_ACPI_SUBSYSTEM_ACTIVATED (0x20800af0, no parameters) are ROUTE_TO_PHYSICAL |
// INTERNAL (0xc0, `g_subdevice_nvoc.c`). Stock answers a caller outside RM in `_rmapiRmControl` (size: 0x1f) and then
// in `serverControl_ValidateCookie` (`_nv056312rm` +0x65: INTERNAL without `bInternal`: 0x56), on every chip, before
// the physical handler runs and before anything is copied in or out.
#[test]
fn display_internal_controls_are_refused_to_callers_outside_rm_as_stock() {
    let mut server = Server::<4, 64>::new();
    let mut objects = Reached(0);
    let root = subdevice_tree(&mut server, &mut objects, &CALLER);
    let admin = Caller {
        admin: true,
        ..CALLER
    };
    for (cmd, size) in [(0x2080_0a01, 36), (0x2080_0a4b, 4), (0x2080_0af0, 0)] {
        assert_eq!(control_info(cmd).unwrap().flags, 0xc0, "{cmd:#x}");
        assert_eq!(
            control_info(cmd).unwrap().param_size,
            size as u32,
            "{cmd:#x}"
        );
        for who in [&CALLER, &admin] {
            let (st, bytes) = subdevice_control_bytes(
                &mut server,
                &mut objects,
                who,
                root,
                (cmd, size, size != 0),
                0xa5,
            );
            assert_eq!(st, status::NOT_SUPPORTED, "{cmd:#x}");
            assert!(
                bytes.iter().all(|&b| b == 0xa5),
                "{cmd:#x}: nothing written"
            );
            // A size that is not the exported one, or a pointer without a size: INVALID_ARGUMENT first.
            let (st, bytes) = subdevice_control_bytes(
                &mut server,
                &mut objects,
                who,
                root,
                (cmd, size + 4, true),
                0xa5,
            );
            assert_eq!(st, status::INVALID_ARGUMENT, "{cmd:#x} + 4");
            assert!(
                bytes.iter().all(|&b| b == 0xa5),
                "{cmd:#x} + 4: nothing written"
            );
        }
        if size == 0 {
            let (st, _) = subdevice_control_bytes(
                &mut server,
                &mut objects,
                &CALLER,
                root,
                (cmd, 0, true),
                0xa5,
            );
            assert_eq!(
                st,
                status::INVALID_ARGUMENT,
                "{cmd:#x}: pointer without a size"
            );
        }
    }
    assert_eq!(objects.0, 0, "no refused control reaches the object layer");
}

// nvdriver's in-kernel callers pass the INTERNAL check (`ControlMethod::caller_check`); stock refuses them too
// (`Nv04ControlKernel` uses RMAPI_EXTERNAL, `bInternal` false): stock divergence SD-245.
#[test]
fn display_internal_controls_reach_the_object_layer_for_kernel_callers() {
    let mut server = Server::<4, 64>::new();
    let mut objects = Reached(0);
    let kernel = Caller {
        owner: KERNEL_MODESET_OWNER,
        ..CALLER
    };
    let root = subdevice_tree(&mut server, &mut objects, &kernel);
    for (cmd, size) in [(0x2080_0a01, 36), (0x2080_0a4b, 4), (0x2080_0af0, 0)] {
        let (st, _) = subdevice_control_bytes(
            &mut server,
            &mut objects,
            &kernel,
            root,
            (cmd, size, size != 0),
            0xa5,
        );
        assert_eq!(st, status::OK, "{cmd:#x}");
    }
    assert_eq!(objects.0, 3);
}

// NV2080_CTRL_CMD_INTERNAL_PERF_PFM_REQ_HNDLR_DEPENDENCY_CHECK (0x20800a45, no parameters) is ROUTE_TO_PHYSICAL |
// INTERNAL (0xc0) too: NOT_SUPPORTED to every caller outside RM, INVALID_ARGUMENT for parameters, as stock. An
// in-kernel caller passes (stock divergence SD-246).
#[test]
fn pfm_dependency_check_is_refused_to_callers_outside_rm_as_stock() {
    let mut server = Server::<4, 64>::new();
    let mut objects = Reached(0);
    let root = subdevice_tree(&mut server, &mut objects, &CALLER);
    let cmd = 0x2080_0a45;
    assert_eq!(control_info(cmd).unwrap().flags, 0xc0);
    assert_eq!(control_info(cmd).unwrap().param_size, 0);
    let admin = Caller {
        admin: true,
        ..CALLER
    };
    for who in [&CALLER, &admin] {
        let (st, _) =
            subdevice_control_bytes(&mut server, &mut objects, who, root, (cmd, 0, false), 0xa5);
        assert_eq!(st, status::NOT_SUPPORTED);
        for (size, pointer) in [(0, true), (4, true)] {
            let (st, bytes) = subdevice_control_bytes(
                &mut server,
                &mut objects,
                who,
                root,
                (cmd, size, pointer),
                0xa5,
            );
            assert_eq!(st, status::INVALID_ARGUMENT, "{size}");
            assert!(bytes.iter().all(|&b| b == 0xa5), "{size}: nothing written");
        }
    }
    assert_eq!(objects.0, 0, "no refused control reaches the object layer");
    let kernel = Caller {
        owner: KERNEL_MODESET_OWNER,
        ..CALLER
    };
    let mut server = Server::<4, 64>::new();
    let root = subdevice_tree(&mut server, &mut objects, &kernel);
    let (st, _) = subdevice_control_bytes(
        &mut server,
        &mut objects,
        &kernel,
        root,
        (cmd, 0, false),
        0xa5,
    );
    assert_eq!(st, status::OK);
    assert_eq!(objects.0, 1);
}

#[test]
fn native_control_keeps_non_privileged_admin_and_kernel_controls() {
    let mut server = Server::<4, 64>::new();
    let mut objects = Reached(0);
    let root = subdevice_tree(&mut server, &mut objects, &CALLER);
    // NON_PRIVILEGED (0x48) for a user.
    assert_eq!(
        subdevice_control(&mut server, &mut objects, &CALLER, root, 0x2080_0112, 12),
        status::OK
    );
    let admin = Caller {
        admin: true,
        ..CALLER
    };
    // PRIVILEGED for an administrator.
    assert_eq!(
        subdevice_control(&mut server, &mut objects, &admin, root, 0x2080_012b, 560),
        status::OK
    );
    assert_eq!(objects.0, 2);
}

// A control with an access right (RS_ACCESS_NICE, 0x2) needs admin, as in the GSP route `validate`.
// 0x20801115 has flags 0x68 (NON_PRIVILEGED) and access right 2.
#[test]
fn native_control_refuses_access_right_controls_to_users() {
    let mut server = Server::<4, 64>::new();
    let mut objects = Reached(0);
    let root = subdevice_tree(&mut server, &mut objects, &CALLER);
    assert_eq!(
        subdevice_control(&mut server, &mut objects, &CALLER, root, 0x2080_1115, 8),
        status::INSUFFICIENT_PERMISSIONS
    );
    assert_eq!(objects.0, 0);
    let admin = Caller {
        admin: true,
        ..CALLER
    };
    assert_eq!(
        subdevice_control(&mut server, &mut objects, &admin, root, 0x2080_1115, 8),
        status::OK
    );
    assert_eq!(objects.0, 1);
}

// SET_INTERLEAVE_LEVEL (access right 2) is gated by the kernel adapter (`on_interleave_request`), not here.
#[test]
fn native_control_leaves_interleave_level_to_the_kernel_gate() {
    let mut server = Server::<4, 64>::new();
    let mut objects = Reached(0);
    let root = subdevice_tree(&mut server, &mut objects, &CALLER);
    let size = resources::parameter_size(0xa06c, true).unwrap() as usize;
    let mut params = std::vec![0u8; size];
    let (st, _) = alloc_as(
        &mut server,
        &mut objects,
        &CALLER,
        (root, 0x100, 0x200, 0xa06c),
        &mut params,
    );
    assert_eq!(st, status::OK);
    let control = Control {
        client: root,
        object: 0x200,
        cmd: 0xa06c_0107,
        flags: 0,
        params_size: 4,
        pointer_nonnull: true,
    };
    let st = server.control(
        &CALLER,
        &control,
        &mut [2, 0, 0, 0],
        &EMPTY,
        &mut objects,
        &mut UserWrites::default(),
    );
    assert_eq!(st, status::OK);
    assert_eq!(objects.0, 1);
}

// `ksmdbgssnConstruct_IMPL` (CPU-RM): the debugged client and its 3D object must exist and the
// caller needs debug rights on the object. A user may not attach a debugger to another user's object.
#[test]
fn debugger_alloc_refuses_a_foreign_app_client() {
    let mut server = Server::<4, 64>::new();
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let victim_caller = Caller { owner: 8, ..CALLER };
    let victim = subdevice_tree(&mut server, &mut objects, &victim_caller);
    let attacker = subdevice_tree(&mut server, &mut objects, &CALLER);
    let mut params = [0u8; 12];
    params[4..8].copy_from_slice(&victim.to_le_bytes());
    params[8..12].copy_from_slice(&0x101u32.to_le_bytes());
    let (st, _) = alloc_as(
        &mut server,
        &mut objects,
        &CALLER,
        (attacker, 0x100, 0x200, 0x83de),
        &mut params,
    );
    assert_eq!(st, status::INSUFFICIENT_PERMISSIONS);
    assert!(server.object(attacker, 0x200).is_none());
    // A target object that does not exist under the app client.
    params[4..8].copy_from_slice(&attacker.to_le_bytes());
    params[8..12].copy_from_slice(&0x999u32.to_le_bytes());
    let (st, _) = alloc_as(
        &mut server,
        &mut objects,
        &CALLER,
        (attacker, 0x100, 0x201, 0x83de),
        &mut params,
    );
    assert_eq!(st, status::INVALID_OBJECT_PARENT);
}

#[test]
fn debugger_alloc_returns_invalid_client_for_a_missing_app_client() {
    let mut server = Server::<4, 64>::new();
    let mut objects = Reached(0);
    let root = subdevice_tree(&mut server, &mut objects, &CALLER);
    let mut params = [0u8; 12];
    params[4..8].copy_from_slice(&(root + 1).to_le_bytes());
    params[8..12].copy_from_slice(&0x101u32.to_le_bytes());
    let (st, _) = alloc_as(
        &mut server,
        &mut objects,
        &CALLER,
        (root, 0x100, 0x200, 0x83de),
        &mut params,
    );
    assert_eq!(st, status::INVALID_CLIENT);
}

#[test]
fn debugger_alloc_keeps_own_client_not_admin() {
    let mut server = Server::<4, 64>::new();
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let victim_caller = Caller { owner: 8, ..CALLER };
    let victim = subdevice_tree(&mut server, &mut objects, &victim_caller);
    let own = subdevice_tree(&mut server, &mut objects, &CALLER);
    // hAppClient 0 names the caller's own client.
    let mut params = [0u8; 12];
    params[8..12].copy_from_slice(&0x101u32.to_le_bytes());
    let (st, _) = alloc_as(
        &mut server,
        &mut objects,
        &CALLER,
        (own, 0x100, 0x200, 0x83de),
        &mut params,
    );
    assert_eq!(st, status::OK);
    params[4..8].copy_from_slice(&victim.to_le_bytes());
    let admin = Caller {
        admin: true,
        ..CALLER
    };
    // RS_ACCESS_DEBUG has no RS_ACCESS_FLAG_ALLOW_PRIVILEGED (rs_access_rights.c): an administrator needs a share too
    let (st, _) = alloc_as(
        &mut server,
        &mut objects,
        &admin,
        (own, 0x100, 0x201, 0x83de),
        &mut params,
    );
    assert_eq!(st, status::INSUFFICIENT_PERMISSIONS);
}

/// A debugger session (0x83de) under client `attacker`'s device 0x100, named `handle`, on the victim's 0x101: the
/// status of its alloc (`ksmdbgssnConstruct_IMPL` checks RS_ACCESS_DEBUG on the victim's object).
fn debugger(
    server: &mut Server<4, 64>,
    objects: &mut AnyClass,
    attacker: u32,
    handle: u32,
    victim: u32,
) -> NvStatus {
    let mut params = [0u8; 12];
    params[4..8].copy_from_slice(&victim.to_le_bytes());
    params[8..12].copy_from_slice(&0x101u32.to_le_bytes());
    alloc_as(
        server,
        objects,
        &CALLER,
        (attacker, 0x100, handle, 0x83de),
        &mut params,
    )
    .0
}

// `ksmdbgssnConstruct_IMPL` checks RS_ACCESS_DEBUG: a share that grants only RS_ACCESS_DUP_OBJECT, direct
// (`NV_ESC_RM_SHARE`) or inherited (0xd04), admits no debugger; one that includes the debug right does.
#[test]
fn debugger_alloc_needs_the_debug_right_of_a_share() {
    let mut server = Server::<4, 64>::new();
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let victim_caller = Caller { owner: 8, ..CALLER };
    let victim = subdevice_tree(&mut server, &mut objects, &victim_caller);
    let attacker = subdevice_tree(&mut server, &mut objects, &CALLER);
    // direct CLIENT share with the dup right only, then the debug right composed onto it
    assert_eq!(
        server.share_resource(
            &victim_caller,
            victim,
            0x101,
            attacker,
            3,
            0,
            ACCESS_DUP_OBJECT
        ),
        status::OK
    );
    assert_eq!(
        debugger(&mut server, &mut objects, attacker, 0x200, victim),
        status::INSUFFICIENT_PERMISSIONS
    );
    assert_eq!(
        server.share_resource(&victim_caller, victim, 0x101, attacker, 3, 4, ACCESS_DEBUG),
        status::OK
    );
    assert_eq!(
        debugger(&mut server, &mut objects, attacker, 0x201, victim),
        status::OK
    );
    // revoking the debug right leaves the dup right
    assert_eq!(
        server.share_resource(&victim_caller, victim, 0x101, attacker, 3, 5, ACCESS_DEBUG),
        status::OK
    );
    assert_eq!(
        debugger(&mut server, &mut objects, attacker, 0x202, victim),
        status::INSUFFICIENT_PERMISSIONS
    );
    assert!(server.may_dup_from(&CALLER, attacker, victim, 0x101));
    // the inherited policy of the victim's client, dup right only, then with the debug right; it reaches an object
    // whose own list was never modified, so it is another victim's (`rsAccessGetActiveShareList`)
    let victim = subdevice_tree(&mut server, &mut objects, &victim_caller);
    let inherit = |server: &mut Server<4, 64>, objects: &mut AnyClass, mask: u32| {
        let mut p = [0u8; 12];
        p[0..4].copy_from_slice(&attacker.to_le_bytes());
        p[4..8].copy_from_slice(&mask.to_le_bytes());
        p[8..10].copy_from_slice(&3u16.to_le_bytes());
        p[10] = 0;
        server.control(
            &victim_caller,
            &Control {
                client: victim,
                object: victim,
                cmd: 0xd04,
                flags: 0,
                params_size: 12,
                pointer_nonnull: true,
            },
            &mut p,
            &EMPTY,
            objects,
            &mut UserWrites::default(),
        )
    };
    assert_eq!(
        inherit(&mut server, &mut objects, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert_eq!(
        debugger(&mut server, &mut objects, attacker, 0x203, victim),
        status::INSUFFICIENT_PERMISSIONS
    );
    assert_eq!(inherit(&mut server, &mut objects, ACCESS_DEBUG), status::OK);
    assert_eq!(
        debugger(&mut server, &mut objects, attacker, 0x204, victim),
        status::OK
    );
}

// A direct share keeps its access mask (`rsShareListInsert` / `rsShareListRemove`): a policy without the dup right
// admits no duplication, a compose grant adds rights to the policy, a revoke takes them away and a policy left
// with no right goes.
#[test]
fn a_direct_share_grants_only_the_rights_of_its_mask() {
    let mut server = Server::<4, 64>::new();
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let owner = Caller { owner: 8, ..CALLER };
    let root = subdevice_tree(&mut server, &mut objects, &owner);
    let dst = subdevice_tree(&mut server, &mut objects, &CALLER);
    let stranger = Caller {
        owner: 9,
        pid: 99,
        ..CALLER
    };
    // ALL with the debug right only: no duplication
    assert_eq!(
        server.share_resource(&owner, root, 0x101, 0, 1, 0, ACCESS_DEBUG),
        status::OK
    );
    assert!(!server.may_dup_from(&stranger, dst, root, 0x101));
    // a compose grant adds the dup right to the same ALL policy, a revoke of it takes it away again
    assert_eq!(
        server.share_resource(&owner, root, 0x101, 0, 1, 4, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, dst, root, 0x101));
    assert_eq!(
        server.share_resource(&owner, root, 0x101, 0, 1, 5, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(!server.may_dup_from(&stranger, dst, root, 0x101));
    // a CLIENT target with a zero mask grants nothing; composing the dup right onto it does
    assert_eq!(
        server.share_resource(&owner, root, 0x101, dst, 3, 0, 0),
        status::OK
    );
    assert!(!server.may_dup_from(&stranger, dst, root, 0x101));
    assert_eq!(
        server.share_resource(&owner, root, 0x101, dst, 3, 4, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, dst, root, 0x101));
    // revoking its only right removes the target
    assert_eq!(
        server.share_resource(&owner, root, 0x101, dst, 3, 5, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(!server.may_dup_from(&stranger, dst, root, 0x101));
}

// `rsAccessGetActiveShareList` takes the nearest modified list on the way up: the first change to an
// object's list hides the client's inherited list from it and its children; a compose starts from a copy of it.
#[test]
fn a_replaced_share_list_hides_the_inherited_one() {
    let mut server = Server::<4, 64>::new();
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let owner = Caller { owner: 8, ..CALLER };
    let root = subdevice_tree(&mut server, &mut objects, &owner);
    let dst = subdevice_tree(&mut server, &mut objects, &CALLER);
    let stranger = Caller {
        owner: 9,
        pid: 99,
        ..CALLER
    };
    let mut all = [0u8; 12];
    all[4..8].copy_from_slice(&ACCESS_DUP_OBJECT.to_le_bytes());
    all[8..10].copy_from_slice(&1u16.to_le_bytes());
    assert_eq!(
        server.control(
            &owner,
            &Control {
                client: root,
                object: root,
                cmd: 0xd04,
                flags: 0,
                params_size: 12,
                pointer_nonnull: true,
            },
            &mut all,
            &EMPTY,
            &mut objects,
            &mut UserWrites::default(),
        ),
        status::OK
    );
    let may =
        |server: &Server<4, 64>, object: u32| server.may_dup_from(&stranger, dst, root, object);
    assert!(may(&server, 0x100) && may(&server, 0x101));
    // a compose grant keeps what is inherited
    assert_eq!(
        server.share_resource(&owner, root, 0x101, 0, 4, 4, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(may(&server, 0x101));
    // a refused call changes nothing
    assert_eq!(
        server.share_resource(&owner, root, 0x101, 0, 99, 4, ACCESS_DUP_OBJECT),
        status::INVALID_ARGUMENT
    );
    assert!(may(&server, 0x101));
    // a compose revoke on the subdevice withdraws the inherited grant there only
    assert_eq!(
        server.share_resource(&owner, root, 0x101, 0, 1, 5, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(!may(&server, 0x101) && may(&server, 0x100));
    // a list replaced on the device holds for its children too
    let root = subdevice_tree(&mut server, &mut objects, &owner);
    assert_eq!(
        server.control(
            &owner,
            &Control {
                client: root,
                object: root,
                cmd: 0xd04,
                flags: 0,
                params_size: 12,
                pointer_nonnull: true,
            },
            &mut all,
            &EMPTY,
            &mut objects,
            &mut UserWrites::default(),
        ),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, dst, root, 0x101));
    assert_eq!(
        server.share_resource(&owner, root, 0x100, 0, 4, 0, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(!server.may_dup_from(&stranger, dst, root, 0x100));
    assert!(!server.may_dup_from(&stranger, dst, root, 0x101));
}

/// An owner tree plus two destination clients B and C, and a caller of another owner and process.
fn share_fixture() -> (Server<4, 64>, AnyClass, Caller, u32, u32, u32, Caller) {
    let mut server = Server::<4, 64>::new();
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let owner = Caller { owner: 8, ..CALLER };
    let root = subdevice_tree(&mut server, &mut objects, &owner);
    let b = subdevice_tree(&mut server, &mut objects, &CALLER);
    let c = subdevice_tree(&mut server, &mut objects, &CALLER);
    let stranger = Caller {
        owner: 9,
        pid: 99,
        ..CALLER
    };
    (server, objects, owner, root, b, c, stranger)
}

// A compose on an object starts from a copy of the active list (`clientShareResource_IMPL`), so an inherited REQUIRE
// also withholds the rights the object composes on top.
#[test]
fn a_composed_grant_keeps_an_inherited_require() {
    let (mut server, _objects, owner, root, b, c, stranger) = share_fixture();
    // on the client handle: ALL may dup, as long as the destination is B
    assert_eq!(
        server.share_resource(&owner, root, root, 0, 1, 0, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert_eq!(
        server.share_resource(&owner, root, root, b, 3, 6, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, b, root, 0x101));
    assert!(!server.may_dup_from(&stranger, c, root, 0x101));
    // an ALL grant composed onto the subdevice does not admit C
    assert_eq!(
        server.share_resource(&owner, root, 0x101, 0, 1, 4, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, b, root, 0x101));
    assert!(!server.may_dup_from(&stranger, c, root, 0x101));
}

// An object without a list of its own uses the nearest modified list on the way up (`rsAccessGetActiveShareList`),
// a CLIENT grant included.
#[test]
fn an_unmodified_child_uses_the_list_of_its_parent() {
    let (mut server, _objects, owner, root, b, c, stranger) = share_fixture();
    assert_eq!(
        server.share_resource(&owner, root, 0x100, b, 3, 0, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, b, root, 0x100));
    assert!(server.may_dup_from(&stranger, b, root, 0x101));
    assert!(!server.may_dup_from(&stranger, c, root, 0x100));
    assert!(!server.may_dup_from(&stranger, c, root, 0x101));
}

// The first compose revoke on an object copies the active list and then takes only the revoked rights away
// (`rsShareListRemove`), so the inherited rights it does not name stay.
#[test]
fn a_compose_revoke_keeps_the_inherited_rights_it_does_not_name() {
    let (mut server, mut objects, owner, root, b, _c, stranger) = share_fixture();
    assert_eq!(
        server.share_resource(
            &owner,
            root,
            root,
            0,
            1,
            0,
            ACCESS_DUP_OBJECT | ACCESS_DEBUG
        ),
        status::OK
    );
    // the inherited debug right admits a debugger before the revoke, not after it; the dup right stays
    assert_eq!(
        debugger(&mut server, &mut objects, b, 0x1ff, root),
        status::OK
    );
    assert_eq!(
        server.share_resource(&owner, root, 0x101, 0, 1, 5, ACCESS_DEBUG),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, b, root, 0x101));
    assert_eq!(
        debugger(&mut server, &mut objects, b, 0x200, root),
        status::INSUFFICIENT_PERMISSIONS
    );
    // revoking the dup right too leaves no right: the subdevice is no longer shared, the device still is
    assert_eq!(
        server.share_resource(&owner, root, 0x101, 0, 1, 5, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(!server.may_dup_from(&stranger, b, root, 0x101));
    assert!(server.may_dup_from(&stranger, b, root, 0x100));
}

// A REQUIRE policy of the source client's inherited list withholds its rights from that list's grants when the
// caller does not meet it (`_rsAccessGetSharedRights`, rs_access_map.c): an inherited allow is not enough alone.
#[test]
fn an_inherited_require_withholds_the_rights_of_the_inherited_grants() {
    let mut server = Server::<4, 64>::new();
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let owner = Caller { owner: 8, ..CALLER };
    let root = subdevice_tree(&mut server, &mut objects, &owner);
    let allowed = subdevice_tree(&mut server, &mut objects, &CALLER);
    let other = subdevice_tree(&mut server, &mut objects, &CALLER);
    let stranger = Caller {
        owner: 9,
        pid: 99,
        ..CALLER
    };
    let inherit =
        |server: &mut Server<4, 64>, objects: &mut AnyClass, target: u32, kind: u16, action: u8| {
            let mut p = [0u8; 12];
            p[0..4].copy_from_slice(&target.to_le_bytes());
            p[4..8].copy_from_slice(&ACCESS_DUP_OBJECT.to_le_bytes());
            p[8..10].copy_from_slice(&kind.to_le_bytes());
            p[10] = action;
            server.control(
                &owner,
                &Control {
                    client: root,
                    object: root,
                    cmd: 0xd04,
                    flags: 0,
                    params_size: 12,
                    pointer_nonnull: true,
                },
                &mut p,
                &EMPTY,
                objects,
                &mut UserWrites::default(),
            )
        };
    // an inherited ALL allow lets a stranger dup into any client
    assert_eq!(inherit(&mut server, &mut objects, 0, 1, 0), status::OK);
    assert!(server.may_dup_from(&stranger, allowed, root, 0x101));
    assert!(server.may_dup_from(&stranger, other, root, 0x101));
    // a RS_SHARE_TYPE_GPU REQUIRE on a GpuResource (the subdevice) is met only by a dup under its device
    // (gpu_resource.c:285-321), and `may_dup_from` names no destination parent
    assert_eq!(inherit(&mut server, &mut objects, 0, 6, 6), status::OK);
    assert!(!server.may_dup_from(&stranger, allowed, root, 0x101));
    assert!(server.may_dup_from_device(&stranger, allowed, root, 0x101, true));
    // the owner's own right does not come from the list
    assert!(server.may_dup_from(&owner, other, root, 0x101));
    // a plain allow starts the list over; a composed REQUIRE naming one client keeps the dup right from every other
    assert_eq!(inherit(&mut server, &mut objects, 0, 1, 0), status::OK);
    assert_eq!(
        inherit(&mut server, &mut objects, allowed, 3, 6),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, allowed, root, 0x101));
    assert!(!server.may_dup_from(&stranger, other, root, 0x101));
    // the named client going away removes its grants, not the requirement (`clientFreeAccessBackRefs_IMPL`), and a
    // client that takes the handle afterwards does not meet it
    assert!(server.free_client_by_handle(allowed, &mut objects));
    assert!(!server.may_dup_from(&stranger, other, root, 0x101));
    let mut again = Alloc {
        root: allowed,
        parent: 0,
        new: 0,
        class: 0x41,
        flags: 0,
    };
    assert_eq!(
        server.alloc(&stranger, &mut again, false, &mut [], &mut objects),
        status::OK
    );
    assert!(!server.may_dup_from(&stranger, allowed, root, 0x101));
    // a revoke naming the freed client's handle still lifts the requirement
    assert_eq!(
        inherit(&mut server, &mut objects, allowed, 3, 7),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, other, root, 0x101));
}

#[test]
fn gss_legacy_controls_are_not_sized_by_an_exported_row_under_615() {
    use crate::rmapi::abi::{self, Abi};
    let mut server: Server<4, 64> = Server::new();
    let mut request = Alloc {
        root: 0,
        parent: 0,
        new: 0,
        class: 0x41,
        flags: 0,
    };
    assert_eq!(
        server.alloc(&CALLER, &mut request, false, &mut [], &mut NoObjects),
        status::OK
    );
    let control = |cmd: u32, params_size: u32| Control {
        client: request.new,
        object: request.new,
        cmd,
        flags: 0,
        params_size,
        pointer_nonnull: params_size != 0,
    };
    // 0x208081f4 is exported by a 615 class with 2052 bytes; the 615 RM forwards it to GSP-RM before any lookup
    let row = abi::tables(Abi::Gmc)
        .methods
        .iter()
        .find(|m| m.id == 0x2080_81f4)
        .map(|m| m.param_size);
    assert_eq!(row, Some(2052));
    abi::set_thread_override(Some(Abi::Gmc));
    let gss = server.control_plan(&CALLER, &control(0x2080_81f4, 7));
    // an ordinary 615 control keeps its fixed size
    let ordinary = server.control_plan(&CALLER, &control(0x2080_0102, 7));
    abi::set_thread_override(None);
    assert_eq!(gss, ControlPlan::Copy(7));
    assert_eq!(ordinary, ControlPlan::Done(status::INVALID_ARGUMENT));
}

#[test]
fn global_control_index_preserves_first_match_and_misses() {
    use super::control_lookup::first_by_id;
    use super::control_table::METHODS;
    for method in &METHODS {
        let expected = METHODS.iter().find(|entry| entry.id == method.id);
        assert!(core::ptr::eq(
            first_by_id(method.id).unwrap(),
            expected.unwrap()
        ));
        for neighbor in [method.id.wrapping_sub(1), method.id.wrapping_add(1)] {
            assert_eq!(
                first_by_id(neighbor),
                METHODS.iter().find(|entry| entry.id == neighbor)
            );
        }
    }
    for command in [0, 1, u32::MAX] {
        assert_eq!(
            first_by_id(command),
            METHODS.iter().find(|entry| entry.id == command)
        );
    }
}

std::thread_local! {
    /// The most entries a [`LimitedVec`] of this test thread may grow to: lowering it makes allocation fail from then
    /// on, while room already reserved stays.
    static VEC_LIMIT: core::cell::Cell<usize> = const { core::cell::Cell::new(usize::MAX) };
}

/// Vector storage that keeps the capacity it reserved and grows no further than [`VEC_LIMIT`]: room is the backing
/// vector's real capacity, so a push within it never allocates, and one past it allocates only in
/// [`Self::grow_to`].
struct LimitedVec<T> {
    items: Vec<T>,
}
impl<T> LimitedVec<T> {
    fn grow_to(&mut self, min: usize) -> bool {
        if min <= self.items.capacity() {
            return true;
        }
        if min > VEC_LIMIT.with(|limit| limit.get()) {
            return false;
        }
        // `try_reserve_exact` takes the amount beyond the current length
        self.items.try_reserve_exact(min - self.items.len()).is_ok()
    }
}
impl<T> super::slab::VecStorage<T> for LimitedVec<T> {
    const EMPTY: Self = Self { items: Vec::new() };
    fn as_slice(&self) -> &[T] {
        self.items.as_slice()
    }
    fn as_mut_slice(&mut self) -> &mut [T] {
        self.items.as_mut_slice()
    }
    fn clear(&mut self) {
        self.items.clear();
    }
    fn try_push(&mut self, value: T) -> bool {
        if !self.grow_to(self.items.len() + 1) {
            return false;
        }
        self.items.push(value);
        true
    }
    fn pop(&mut self) -> Option<T> {
        self.items.pop()
    }
    fn reserve_total(&mut self, min_cap: usize) -> bool {
        self.grow_to(min_cap)
    }
}
struct LimitedAlloc;
impl super::slab::RmAlloc for LimitedAlloc {
    type Slots<T> = Vec<Option<T>>;
    type Vec<T> = LimitedVec<T>;
}

/// The deepest chain of `any_parent` objects the server admits (`MAX_RESOURCE_DEPTH`, #2083; a chain deeper than the
/// free-order walk can no longer be built) is freed with its client children first, and nothing stays behind.
#[test]
fn a_client_free_destroys_the_deepest_chain_children_first() {
    type ChainServer = Server<4, 64, LimitedAlloc>;
    VEC_LIMIT.with(|limit| limit.set(usize::MAX));
    let mut server = std::boxed::Box::new(ChainServer::new());
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let mut alloc = |server: &mut ChainServer, root: u32, parent: u32, new: u32, class: u32| {
        // the client (0x41) is allocated without parameters, as `alloc_root` above does
        let nonnull = class != 0x41;
        let size = resources::parameter_size(class, nonnull).unwrap() as usize;
        let mut params = std::vec![0u8; size];
        let mut request = Alloc {
            root,
            parent,
            new,
            class,
            flags: 0,
        };
        let st = server.alloc(&CALLER, &mut request, nonnull, &mut params, &mut objects);
        (st, request.new)
    };
    let (st, root) = alloc(&mut server, 0, 0, 0, 0x41);
    assert_eq!(st, status::OK);
    assert_eq!(alloc(&mut server, root, root, 0x100, 0x80).0, status::OK);
    // 0x2 (context DMA) takes any parent, so it can nest in itself: 0x100 is at depth 1, the chain below it fills
    // the depths up to MAX_RESOURCE_DEPTH, and one more level is refused
    let chain = u32::from(MAX_RESOURCE_DEPTH) - 1;
    let mut parent = 0x100;
    for handle in 0x200u32..0x200 + chain {
        assert_eq!(
            alloc(&mut server, root, parent, handle, 0x2).0,
            status::OK,
            "{handle:#x}"
        );
        parent = handle;
    }
    assert_eq!(
        alloc(&mut server, root, parent, 0x200 + chain, 0x2).0,
        status::INVALID_OBJECT_PARENT
    );
    objects.destroyed.clear();
    let freed = server.free(&CALLER, root, root, &mut objects);
    assert_eq!((freed.status, freed.client), (status::OK, true));
    assert_eq!((server.client_count(), server.resource_count()), (0, 0));
    let at = |handle: u32| objects.destroyed.iter().position(|h| *h == handle).unwrap();
    for handle in 0x200u32 + 1..0x200 + chain {
        assert!(at(handle) < at(handle - 1), "{handle:#x} after its parent");
    }
    assert!(at(0x200) < at(0x100));
}

/// A resource is inserted only with room for it in the pending-free list, so every later free (a subtree below the
/// client, then the client) frees all of its resources, children first, even once nothing can be allocated any more;
/// a resource the list has no room for is refused, and the client's handle and resource handles can be reused after.
#[test]
fn frees_need_no_allocation_and_leave_nothing_behind() {
    type LimitedServer = Server<4, 64, LimitedAlloc>;
    let mut server = std::boxed::Box::new(LimitedServer::new());
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let alloc_root = |server: &mut LimitedServer, objects: &mut AnyClass, handle: u32| {
        let mut request = Alloc {
            root: handle,
            parent: 0,
            new: 0,
            class: 0x41,
            flags: 0,
        };
        let st = server.alloc(&CALLER, &mut request, false, &mut [], objects);
        (st, request.new)
    };
    let alloc_child = |server: &mut LimitedServer,
                       objects: &mut AnyClass,
                       root: u32,
                       (handle, class, parent): (u32, u32, u32)| {
        let size = resources::parameter_size(class, true).unwrap() as usize;
        let mut params = std::vec![0u8; size];
        let mut request = Alloc {
            root,
            parent: if parent == 0 { root } else { parent },
            new: handle,
            class,
            flags: 0,
        };
        server.alloc(&CALLER, &mut request, true, &mut params, objects)
    };
    let tree = [
        (0x100u32, 0x80u32, 0u32),
        (0x101, 0x2080, 0x100),
        (0x120, 0x40, 0x100),
    ];
    let channel = (0x121u32, 0x3eu32, 0x100u32);
    let group = (0x130u32, 0xa06cu32, 0x100u32);

    // Without room in the pending-free list a resource is refused and leaves nothing.
    VEC_LIMIT.with(|limit| limit.set(0));
    let (st, root) = alloc_root(&mut server, &mut objects, 0);
    assert_eq!(st, status::OK);
    assert_eq!(
        alloc_child(&mut server, &mut objects, root, tree[0]),
        status::INSUFFICIENT_RESOURCES
    );
    assert!(server.object(root, tree[0].0).is_none());
    assert_eq!(server.resource_count(), 0);

    VEC_LIMIT.with(|limit| limit.set(usize::MAX));
    for entry in tree.into_iter().chain([channel, group]) {
        assert_eq!(
            alloc_child(&mut server, &mut objects, root, entry),
            status::OK,
            "{:#x}",
            entry.0
        );
    }
    assert_eq!(server.resource_count(), tree.len() + 2);

    // Nothing can be allocated now; the GSP-RM pre-free selection is still complete, and a free of the device (not
    // the client) still frees its whole subtree.
    VEC_LIMIT.with(|limit| limit.set(0));
    assert_eq!(
        server.high_priority_free_roots(Some(CALLER.owner), root, 0x100, &objects),
        [group.0]
    );
    let freed = server.free(&CALLER, root, 0x100, &mut objects);
    assert_eq!((freed.status, freed.client), (status::OK, false));
    assert_eq!(server.resource_count(), 0);
    let at = |objects: &AnyClass, handle: u32| {
        objects.destroyed.iter().position(|h| *h == handle).unwrap()
    };
    assert!(at(&objects, 0x101) < at(&objects, 0x100) && at(&objects, 0x120) < at(&objects, 0x100));

    // The same with the client: rebuilt, then freed with nothing to allocate.
    VEC_LIMIT.with(|limit| limit.set(usize::MAX));
    for entry in tree {
        assert_eq!(
            alloc_child(&mut server, &mut objects, root, entry),
            status::OK,
            "{:#x}",
            entry.0
        );
    }
    VEC_LIMIT.with(|limit| limit.set(0));
    objects.destroyed.clear();
    let freed = server.free(&CALLER, root, root, &mut objects);
    assert_eq!((freed.status, freed.client), (status::OK, true));
    assert_eq!((server.client_count(), server.resource_count()), (0, 0));
    assert!(at(&objects, 0x101) < at(&objects, 0x100) && at(&objects, 0x120) < at(&objects, 0x100));

    // The client handle again: nothing of the old client is visible, and its handles are free.
    VEC_LIMIT.with(|limit| limit.set(usize::MAX));
    let (st, again) = alloc_root(&mut server, &mut objects, root);
    assert_eq!((st, again), (status::OK, root));
    for (handle, ..) in tree {
        assert!(server.object(root, handle).is_none(), "{handle:#x}");
    }
    for entry in tree.into_iter().chain([channel]) {
        assert_eq!(
            alloc_child(&mut server, &mut objects, root, entry),
            status::OK,
            "{:#x}",
            entry.0
        );
    }
}

/// A constructor that asks for internal children (`Scope::internal`) on its object.
struct WithChildren {
    children: usize,
    granted: Vec<u32>,
}
impl Objects for WithChildren {
    fn construct(
        &mut self,
        object: &ObjectRef,
        _: &'static ResourceDescriptor,
        _: &mut [u8],
        scope: &Scope,
    ) -> NvStatus {
        self.granted.clear();
        if object.class != 0x80 {
            return status::OK;
        }
        for _ in 0..self.children {
            let Some(handle) = (scope.internal)(object.handle, 0x2080) else {
                return status::INSUFFICIENT_RESOURCES;
            };
            self.granted.push(handle);
        }
        status::OK
    }
    fn destruct(&mut self, _: &ObjectRef) {}
    fn control(&mut self, _: &Caller, _: &ObjectRef, _: &ControlMethod, _: &mut [u8]) -> NvStatus {
        status::NOT_SUPPORTED
    }
}

/// Every internal child a constructor is granted is in the table once the allocation succeeds: room for it (a table
/// slot and its pending-free-list entry) is held before the constructor runs, and without that room the constructor is
/// refused the child, so the allocation fails and leaves nothing. Checked for every growth limit of the list, past the
/// entries it holds for the walk besides one for each table slot.
#[test]
fn granted_internal_children_are_always_inserted() {
    type LimitedServer = Server<4, 64, LimitedAlloc>;
    let (mut succeeded, mut refused) = (0, 0);
    for room in 0..64 {
        let mut server = std::boxed::Box::new(LimitedServer::new());
        let mut objects = WithChildren {
            children: 3,
            granted: Vec::new(),
        };
        VEC_LIMIT.with(|limit| limit.set(usize::MAX));
        let mut request = Alloc {
            root: 0,
            parent: 0,
            new: 0,
            class: 0x41,
            flags: 0,
        };
        assert_eq!(
            server.alloc(&CALLER, &mut request, false, &mut [], &mut objects),
            status::OK
        );
        let root = request.new;

        VEC_LIMIT.with(|limit| limit.set(room));
        let size = resources::parameter_size(0x80, true).unwrap() as usize;
        let mut params = std::vec![0u8; size];
        let mut request = Alloc {
            root,
            parent: root,
            new: 0x100,
            class: 0x80,
            flags: 0,
        };
        let st = server.alloc(&CALLER, &mut request, true, &mut params, &mut objects);
        if st == status::OK {
            succeeded += 1;
            assert_eq!(objects.granted.len(), 3, "room {room}");
            for handle in &objects.granted {
                let child = server.object(root, *handle);
                assert!(
                    child.is_some_and(|child| child.parent == 0x100),
                    "room {room}: {handle:#x}"
                );
            }
            assert_eq!(server.resource_count(), 4, "room {room}");
        } else {
            refused += 1;
            assert_eq!(st, status::INSUFFICIENT_RESOURCES, "room {room}");
            assert!(objects.granted.is_empty(), "room {room}");
            assert_eq!(server.resource_count(), 0, "room {room}");
        }
    }
    VEC_LIMIT.with(|limit| limit.set(usize::MAX));
    assert!(succeeded > 0 && refused > 0, "{succeeded} {refused}");
}

/// Allocates a device whose constructor asks for three internal children in a table of `R` resource slots; returns the
/// status and how many children the constructor was granted.
fn device_with_children_in<const R: usize>() -> (NvStatus, usize) {
    let mut server = std::boxed::Box::new(Server::<4, R>::new());
    let mut objects = WithChildren {
        children: 3,
        granted: Vec::new(),
    };
    let mut request = Alloc {
        root: 0,
        parent: 0,
        new: 0,
        class: 0x41,
        flags: 0,
    };
    assert_eq!(
        server.alloc(&CALLER, &mut request, false, &mut [], &mut objects),
        status::OK
    );
    let root = request.new;
    let size = resources::parameter_size(0x80, true).unwrap() as usize;
    let mut params = std::vec![0u8; size];
    let mut request = Alloc {
        root,
        parent: root,
        new: 0x100,
        class: 0x80,
        flags: 0,
    };
    let st = server.alloc(&CALLER, &mut request, true, &mut params, &mut objects);
    (st, objects.granted.len())
}

/// Internal children are granted all or nothing: a table with room for some but not all that one constructor may ask
/// for refuses the first request, so a constructor never holds an earlier grant when a later one is refused (it would
/// have changed existing objects on the strength of it).
#[test]
fn internal_children_are_granted_all_or_nothing() {
    // The device's slot plus two or three empty ones: room for the three asked for, not for INTERNAL_PER_REQUEST.
    assert_eq!(
        device_with_children_in::<3>(),
        (status::INSUFFICIENT_RESOURCES, 0)
    );
    assert_eq!(
        device_with_children_in::<4>(),
        (status::INSUFFICIENT_RESOURCES, 0)
    );
    assert_eq!(
        device_with_children_in::<{ INTERNAL_PER_REQUEST }>(),
        (status::INSUFFICIENT_RESOURCES, 0)
    );
    // The device's slot and INTERNAL_PER_REQUEST empty ones: every child is granted.
    assert_eq!(
        device_with_children_in::<{ INTERNAL_PER_REQUEST + 1 }>(),
        (status::OK, 3)
    );
    assert_eq!(device_with_children_in::<64>(), (status::OK, 3));
}

const FLAG_PRIVILEGED: u32 = 0x4;
const FLAG_NON_PRIVILEGED: u32 = 0x8;

/// The 580.178.04 commands a 615-or-later client may send without being an administrator, read from the
/// tables: PRIVILEGED in 580.178.04, and NON_PRIVILEGED with the same parameter block in every compiled-in
/// GMCAPI-generation profile.
fn privileged_in_580_only() -> Vec<u32> {
    use crate::rmapi::control_table::METHODS;
    let mut found: Vec<u32> = METHODS
        .iter()
        .filter(|old| old.flags & FLAG_PRIVILEGED != 0)
        .filter(|old| {
            crate::profile::PROFILES.iter().all(|profile| {
                profile.tables.methods.iter().any(|new| {
                    new.id == old.id
                        && new.class == old.class
                        && new.param_size == old.param_size
                        && new.flags & FLAG_NON_PRIVILEGED != 0
                        && new.flags & FLAG_PRIVILEGED == 0
                })
            })
        })
        .map(|old| old.id)
        .collect();
    found.sort_unstable();
    found.dedup();
    found
}

#[test]
fn r615_unprivileged_controls_are_the_ones_the_release_tables_relax() {
    // NV2080_CTRL_CMD_CE_GET_LCE_SHIM_INFO: 0x145 in 580.178.04, 0x149 from 615.71.09 on, 12 bytes in both.
    let relaxed = privileged_in_580_only();
    assert_eq!(relaxed, [0x2080_2a0c]);
    for &cmd in &relaxed {
        assert!(r615_unprivileged_control(cmd));
    }
    // A command the 615 generation relaxed with a different parameter block is not one of them
    // (0x2080_1361: 16 bytes PRIVILEGED in 580.178.04, 8,208 bytes NON_PRIVILEGED from 615.71.09 on).
    assert!(!r615_unprivileged_control(0x2080_1361));
    assert!(!r615_unprivileged_control(0x2080_1362));
}

#[test]
fn lce_shim_info_needs_no_administrator_under_the_580_interface_only() {
    use crate::rmapi::abi::{set_thread_override, Abi};
    const LCE_SHIM_INFO: u32 = 0x2080_2a0c;
    // Still PRIVILEGED in 580.178.04's table: NV2080_CTRL_CMD_CE_UPDATE_PCE_LCE_MAPPINGS_V2 (the next entry).
    const STILL_PRIVILEGED: u32 = 0x2080_2a0d;

    set_thread_override(Some(Abi::R580));
    let method = control_info(LCE_SHIM_INFO).unwrap();
    assert_ne!(method.flags & FLAG_PRIVILEGED, 0);
    assert!(unprivileged_since_r615(LCE_SHIM_INFO));
    assert_ne!(
        control_info(STILL_PRIVILEGED).unwrap().flags & FLAG_PRIVILEGED,
        0
    );
    assert!(!unprivileged_since_r615(STILL_PRIVILEGED));

    // Under a GMCAPI-generation interface the active table is the release's own: nothing is added.
    set_thread_override(Some(Abi::Gmc));
    assert!(!unprivileged_since_r615(LCE_SHIM_INFO));
    set_thread_override(None);
}

#[test]
fn resource_nesting_bound_rejects_excess_depth_and_preserves_descendant_first_destruction() {
    let mut server: Server<4, 32> = Server::new();
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let client = client(&mut server, &mut objects);

    // Nest `NV01_EVENT` (`0x05`, `any_parent: true`, 24-byte required params) down to
    // `MAX_RESOURCE_DEPTH` (depth 1..=8).
    let mut handles = Vec::new();
    let mut parent = client;
    let mut params = [0u8; 24];
    for depth in 1..=MAX_RESOURCE_DEPTH {
        let mut req = Alloc {
            root: client,
            parent,
            new: 0x5000 + u32::from(depth),
            class: 0x05,
            flags: 0,
        };
        assert_eq!(
            server.alloc(&CALLER, &mut req, true, &mut params, &mut objects),
            status::OK,
            "depth {depth} must be allowed"
        );
        handles.push(req.new);
        parent = req.new;
    }

    // Attempting depth MAX_RESOURCE_DEPTH + 1 must fail with INVALID_OBJECT_PARENT on every
    // insertion path (`alloc`, `dup_resource`, `import_resource`, `alloc_internal_resource`,
    // `insert_gsp_mirror`).
    let mut too_deep = Alloc {
        root: client,
        parent,
        new: 0x5100,
        class: 0x05,
        flags: 0,
    };
    assert_eq!(
        server.alloc(&CALLER, &mut too_deep, true, &mut params, &mut objects),
        status::INVALID_OBJECT_PARENT
    );
    let mut dup_h = 0x5101;
    assert_eq!(
        server.dup_resource(&CALLER, client, parent, &mut dup_h, client, handles[0]),
        Err(status::INVALID_OBJECT_PARENT)
    );
    let mut imp_h = 0x5102;
    assert_eq!(
        server.import_resource(&CALLER, client, parent, &mut imp_h, 0x05, 0xa4ecfc, false),
        Err(status::INVALID_OBJECT_PARENT)
    );
    let mut int_h = 0x5103;
    assert_eq!(
        server.alloc_internal_resource(client, parent, &mut int_h, 0x05),
        Err(status::INVALID_OBJECT_PARENT)
    );
    assert_eq!(
        server.insert_gsp_mirror(&CALLER, client, parent, 0x5104, 0x05),
        status::INVALID_OBJECT_PARENT
    );

    // Freeing the client must destroy every descendant strictly before its ancestor, then client,
    // leaving no resources behind.
    let freed = server.free(&CALLER, client, client, &mut objects);
    assert_eq!(freed.status, status::OK);
    assert!(freed.client);
    let mut expected: Vec<u32> = handles.iter().copied().rev().collect();
    expected.push(client);
    assert_eq!(objects.destroyed, expected);
    assert!(
        handles.iter().all(|&h| server.object(client, h).is_none()),
        "all nested handles must be removed on client free"
    );

    // Static invariant: every non-`any_parent` class hierarchy across all compiled-in tables
    // (including any component not reachable from a root descriptor) is acyclic and stays within
    // MAX_RESOURCE_DEPTH < MAX_WALK_DEPTH.
    fn check_table_depth_bounded(table: &[ResourceDescriptor]) -> Result<u8, u32> {
        let mut children: std::collections::BTreeMap<u32, Vec<u32>> =
            std::collections::BTreeMap::new();
        let mut all_nodes: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
        for d in table {
            if d.any_parent {
                continue;
            }
            all_nodes.insert(d.internal_class);
            for &p in d.parents {
                all_nodes.insert(p);
                children.entry(p).or_default().push(d.internal_class);
            }
        }
        fn max_depth(
            node: u32,
            children: &std::collections::BTreeMap<u32, Vec<u32>>,
            visiting: &mut Vec<u32>,
            memo: &mut std::collections::BTreeMap<u32, u8>,
        ) -> Result<u8, u32> {
            if visiting.contains(&node) {
                return Err(node);
            }
            if let Some(&cached) = memo.get(&node) {
                return Ok(cached);
            }
            visiting.push(node);
            let mut best = 0u8;
            if let Some(nexts) = children.get(&node) {
                for &ch in nexts {
                    let sub = 1u8.saturating_add(max_depth(ch, children, visiting, memo)?);
                    if sub > best {
                        best = sub;
                    }
                }
            }
            visiting.pop();
            memo.insert(node, best);
            Ok(best)
        }
        let mut visiting = Vec::new();
        let mut memo = std::collections::BTreeMap::new();
        let mut worst = 0u8;
        for &node in &all_nodes {
            let d = max_depth(node, &children, &mut visiting, &mut memo)?;
            if d > worst {
                worst = d;
            }
        }
        Ok(worst)
    }

    // Negative control: a cycle disconnected from all root descriptors must be caught.
    const DISCONNECTED_CYCLE: [ResourceDescriptor; 2] = [
        ResourceDescriptor {
            class: 0xffe0,
            internal_class: 0xffe0,
            parameter_size: 0,
            required: false,
            multi_instance: true,
            any_parent: false,
            flags: 0,
            free_priority: 0,
            required_rights_count: 0,
            parents: &[0xffe1],
            class_info_symbol: "cycle_a",
        },
        ResourceDescriptor {
            class: 0xffe1,
            internal_class: 0xffe1,
            parameter_size: 0,
            required: false,
            multi_instance: true,
            any_parent: false,
            flags: 0,
            free_priority: 0,
            required_rights_count: 0,
            parents: &[0xffe0],
            class_info_symbol: "cycle_b",
        },
    ];
    assert!(
        check_table_depth_bounded(&DISCONNECTED_CYCLE).is_err(),
        "disconnected cycle must be rejected"
    );

    let main_depth = check_table_depth_bounded(&resources::RESOURCES)
        .expect("580 resource table must be acyclic");
    assert!(
        main_depth <= MAX_RESOURCE_DEPTH && MAX_RESOURCE_DEPTH < MAX_WALK_DEPTH,
        "580 resource table depth {main_depth} exceeds bound {MAX_RESOURCE_DEPTH}/{MAX_WALK_DEPTH}"
    );
    for profile in crate::profile::PROFILES {
        let d = check_table_depth_bounded(profile.tables.resources)
            .expect("profile resource table must be acyclic");
        assert!(
            d <= MAX_RESOURCE_DEPTH && MAX_RESOURCE_DEPTH < MAX_WALK_DEPTH,
            "profile {} resource table depth {d} exceeds bound {MAX_RESOURCE_DEPTH}/{MAX_WALK_DEPTH}",
            profile.version
        );
    }
}

#[test]
fn constructor_internal_children_enforce_max_resource_depth() {
    #[derive(Clone, Copy)]
    enum Mode {
        None,
        UnderOuter,
        ChainedUnderParent,
    }
    struct InternalSpawningAlloc {
        mode: Mode,
        spawned: Vec<u32>,
        destroyed: Vec<u32>,
    }
    impl Objects for InternalSpawningAlloc {
        fn construct(
            &mut self,
            object: &ObjectRef,
            _: &'static ResourceDescriptor,
            _: &mut [u8],
            scope: &Scope,
        ) -> NvStatus {
            match self.mode {
                Mode::None => status::OK,
                Mode::UnderOuter => {
                    let Some(child) = (scope.internal)(object.handle, 0x05) else {
                        return status::INSUFFICIENT_RESOURCES;
                    };
                    self.spawned.push(child);
                    status::OK
                }
                Mode::ChainedUnderParent => {
                    let Some(mid) = (scope.internal)(object.parent, 0x05) else {
                        return status::INSUFFICIENT_RESOURCES;
                    };
                    let Some(leaf) = (scope.internal)(mid, 0x05) else {
                        return status::INSUFFICIENT_RESOURCES;
                    };
                    self.spawned.push(mid);
                    self.spawned.push(leaf);
                    status::OK
                }
            }
        }
        fn destruct(&mut self, object: &ObjectRef) {
            self.destroyed.push(object.handle);
        }
        fn control(
            &mut self,
            _: &Caller,
            _: &ObjectRef,
            _: &ControlMethod,
            _: &mut [u8],
        ) -> NvStatus {
            status::OK
        }
    }

    let mut server: Server<4, 32> = Server::new();
    let mut objects = InternalSpawningAlloc {
        mode: Mode::None,
        spawned: Vec::new(),
        destroyed: Vec::new(),
    };
    let client = client(&mut server, &mut objects);
    let mut params = [0u8; 24];

    // Build a chain of depth 1..=7 (`chain[k]` is at depth `k + 1`).
    let mut chain = Vec::new();
    let mut parent = client;
    for depth in 1..MAX_RESOURCE_DEPTH {
        let mut req = Alloc {
            root: client,
            parent,
            new: 0x6000 + u32::from(depth),
            class: 0x05,
            flags: 0,
        };
        assert_eq!(
            server.alloc(&CALLER, &mut req, true, &mut params, &mut objects),
            status::OK
        );
        chain.push(req.new);
        parent = req.new;
    }
    let depth6 = chain[usize::from(MAX_RESOURCE_DEPTH - 3)];
    let depth7 = chain[usize::from(MAX_RESOURCE_DEPTH - 2)];

    // 1) Internal child under the outer resource:
    //    - outer at depth 8 (parent at depth 7) -> internal child would be depth 9 -> rejected.
    objects.mode = Mode::UnderOuter;
    let mut over_deep_outer = Alloc {
        root: client,
        parent: depth7,
        new: 0x6100,
        class: 0x05,
        flags: 0,
    };
    assert_eq!(
        server.alloc(
            &CALLER,
            &mut over_deep_outer,
            true,
            &mut params,
            &mut objects
        ),
        status::INVALID_OBJECT_PARENT
    );
    assert!(server.object(client, 0x6100).is_none());
    assert!(objects.spawned.is_empty());

    //    - outer at depth 7 (parent at depth 6) -> internal child at depth 8 -> accepted.
    let mut exact_outer = Alloc {
        root: client,
        parent: depth6,
        new: 0x6101,
        class: 0x05,
        flags: 0,
    };
    assert_eq!(
        server.alloc(&CALLER, &mut exact_outer, true, &mut params, &mut objects),
        status::OK
    );
    let outer_child = objects.spawned.pop().expect("internal child created");
    assert!(server.object(client, 0x6101).is_some());
    assert!(server.object(client, outer_child).is_some());

    // 2) Chained internal children (`mid` under `object.parent`, `leaf` under `mid`):
    //    - parent at depth 7 -> `mid` depth 8, `leaf` would be depth 9 -> rejected with nothing
    //      committed (neither outer nor `mid`).
    objects.mode = Mode::ChainedUnderParent;
    let count_before = server.resource_count();
    let mut over_deep_chain = Alloc {
        root: client,
        parent: depth7,
        new: 0x6200,
        class: 0x05,
        flags: 0,
    };
    assert_eq!(
        server.alloc(
            &CALLER,
            &mut over_deep_chain,
            true,
            &mut params,
            &mut objects
        ),
        status::INVALID_OBJECT_PARENT
    );
    assert!(server.object(client, 0x6200).is_none());
    assert_eq!(server.resource_count(), count_before);
    assert!(objects.spawned.is_empty());

    //    - parent at depth 6 -> `mid` depth 7, `leaf` depth 8 -> accepted.
    let mut exact_chain = Alloc {
        root: client,
        parent: depth6,
        new: 0x6201,
        class: 0x05,
        flags: 0,
    };
    assert_eq!(
        server.alloc(&CALLER, &mut exact_chain, true, &mut params, &mut objects),
        status::OK
    );
    assert_eq!(objects.spawned.len(), 2);
    let mid = objects.spawned[0];
    let leaf = objects.spawned[1];
    assert!(server.object(client, 0x6201).is_some());
    assert!(server.object(client, mid).is_some());
    assert!(server.object(client, leaf).is_some());

    // Client teardown destroys every internal descendant strictly before its ancestor.
    let freed = server.free(&CALLER, client, client, &mut objects);
    assert_eq!(freed.status, status::OK);
    let pos = |h: u32| {
        objects
            .destroyed
            .iter()
            .position(|&x| x == h)
            .expect("handle destroyed")
    };
    assert!(pos(outer_child) < pos(0x6101));
    assert!(pos(0x6101) < pos(depth6));
    assert!(pos(leaf) < pos(mid));
    assert!(pos(mid) < pos(depth6));
    assert!(pos(depth7) < pos(depth6));
    assert!(pos(depth6) < pos(client));
}

#[test]
fn only_memory_from_after_the_context_creation_is_the_programs() {
    let mut server: Server<4, 16> = Server::new();
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let (ready, other) = (
        client(&mut server, &mut objects),
        client(&mut server, &mut objects),
    );
    assert!(!server.is_program_memory(ready, 0x5c00_008f), "still busy");
    server.context_ready(ready, 0x5c00_008d);
    assert!(!server.is_program_memory(ready, 0x5c00_000b));
    assert!(!server.is_program_memory(ready, 0x5c00_008d));
    assert!(server.is_program_memory(ready, 0x5c00_008f));
    assert!(!server.is_program_memory(other, 0x5c00_008f));
    assert!(!server.is_program_memory(0x1234, 0x5c00_008f), "no client");
}

#[test]
fn older_context_ready_generation_does_not_overwrite_newer_boundary() {
    let mut server: Server<4, 16> = Server::new();
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let c = client(&mut server, &mut objects);
    let gen_a = server.begin_context_ready(c);
    let gen_b = server.begin_context_ready(c);
    assert!(gen_b > gen_a && gen_a != 0);

    // B publishes first with handle 20; A completes later with handle 10 -> 20 stays library memory.
    server.context_ready_at(c, 20, gen_b);
    server.context_ready_at(c, 10, gen_a);
    assert!(!server.is_program_memory(c, 20));
    assert!(server.is_program_memory(c, 21));

    // A later synchronous enable also supersedes an older deferred enable.
    let gen_c = server.begin_context_ready(c);
    server.context_ready(c, 40);
    server.context_ready_at(c, 30, gen_c);
    assert!(!server.is_program_memory(c, 40));
    assert!(server.is_program_memory(c, 41));
}

/// The CLIENT targets of `NV_ESC_RM_SHARE` stop at 16 per resource: a 17th compose grant to a new client is
/// refused and leaves the earlier grants in place, a grant to a client already named needs no entry whatever that
/// policy's mask, and a plain share starts the list over.
#[test]
fn a_share_list_stops_at_sixteen_policies_and_a_refusal_changes_nothing() {
    let mut server = std::boxed::Box::new(Server::<20, 64>::new());
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let root = client_for(&mut server, &mut objects, &CALLER);
    assert_eq!(
        child(&mut server, &mut objects, root, root, 0x200, 0xcb33),
        status::OK
    );
    let stranger = Caller {
        owner: 8,
        pid: 99,
        ..CALLER
    };
    let clients: Vec<u32> = (0..17)
        .map(|_| client_for(&mut server, &mut objects, &stranger))
        .collect();
    let share = |server: &mut Server<20, 64>, dst: u32, action: u16, mask: u32| {
        server.share_resource(&CALLER, root, 0x200, dst, 3, action, mask)
    };
    // a plain share starts the list with no policy copied (a first COMPOSE would copy the client's active list)
    assert_eq!(
        share(&mut server, clients[0], 0, ACCESS_DUP_OBJECT),
        status::OK
    );
    for &dst in &clients[1..15] {
        assert_eq!(share(&mut server, dst, 4, ACCESS_DUP_OBJECT), status::OK);
    }
    // the 16th names its client with no right yet; composing the dup right onto it takes no new entry
    assert_eq!(share(&mut server, clients[15], 4, 0), status::OK);
    assert!(!server.may_dup_from(&stranger, clients[15], root, 0x200));
    assert_eq!(
        share(&mut server, clients[15], 4, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, clients[15], root, 0x200));
    assert_eq!(
        share(&mut server, clients[3], 4, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert_eq!(
        share(&mut server, clients[16], 4, ACCESS_DUP_OBJECT),
        status::INSUFFICIENT_RESOURCES
    );
    for &dst in &clients[..16] {
        assert!(server.may_dup_from(&stranger, dst, root, 0x200));
    }
    assert!(!server.may_dup_from(&stranger, clients[16], root, 0x200));
    // a revoke that leaves a policy with no right removes it, so a new client fits again
    assert_eq!(
        share(&mut server, clients[0], 5, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(!server.may_dup_from(&stranger, clients[0], root, 0x200));
    assert_eq!(
        share(&mut server, clients[16], 4, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, clients[16], root, 0x200));
    // A plain share replaces the list.
    assert_eq!(
        share(&mut server, clients[0], 0, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, clients[0], root, 0x200));
    assert!(!server.may_dup_from(&stranger, clients[1], root, 0x200));
}

/// A plain share clears the resource's own list before it inserts (`clientShareResource_IMPL`: `listClear`, then
/// `rsShareListInsert`), so replacing a policy reuses its slot and allocates nothing more.
#[test]
fn a_replacing_share_reuses_the_slot_of_the_list_it_clears() {
    let (mut server, _objects, owner, root, b, c, stranger) = share_fixture();
    assert_eq!(
        server.share_resource(&owner, root, 0x101, b, 3, 0, ACCESS_DUP_OBJECT),
        status::OK
    );
    let slots = server.share_policy_slots();
    for dst in [c, b, c] {
        assert_eq!(
            server.share_resource(&owner, root, 0x101, dst, 3, 0, ACCESS_DUP_OBJECT),
            status::OK
        );
        assert_eq!(server.share_policy_slots(), slots);
        assert!(server.may_dup_from(&stranger, dst, root, 0x101));
        assert!(!server.may_dup_from(&stranger, if dst == b { c } else { b }, root, 0x101));
    }
}

/// The share list of a freed resource goes with it: an object that later takes its handle (and slot) is not shared.
#[test]
fn a_freed_resource_takes_its_share_list_along() {
    let mut server = std::boxed::Box::new(Server::<4, 64>::new());
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let mut request = Alloc {
        root: 0,
        parent: 0,
        new: 0,
        class: 0x41,
        flags: 0,
    };
    assert_eq!(
        server.alloc(&CALLER, &mut request, false, &mut [], &mut objects),
        status::OK
    );
    let root = request.new;
    assert_eq!(
        child(&mut server, &mut objects, root, root, 0x200, 0xcb33),
        status::OK
    );
    let stranger = Caller {
        owner: 8,
        pid: 99,
        ..CALLER
    };
    let dst = client_for(&mut server, &mut objects, &stranger);
    assert_eq!(
        server.share_resource(&CALLER, root, 0x200, dst, 3, 4, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, dst, root, 0x200));
    server.free(&CALLER, root, 0x200, &mut objects);
    assert_eq!(
        child(&mut server, &mut objects, root, root, 0x200, 0xcb33),
        status::OK
    );
    assert!(!server.may_dup_from(&stranger, dst, root, 0x200));
}

/// `rsAccessGetActiveShareList` (rs_access_map.c): one list decides. A plain share on an object replaces what its
/// client's list shares; its first COMPOSE copies the client's list, REQUIRE policies included; a modified list on a
/// parent covers the children that never shared.
#[test]
fn an_object_uses_one_active_share_list() {
    let mut server = std::boxed::Box::new(Server::<4, 64>::new());
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let owner = Caller { owner: 8, ..CALLER };
    let root = subdevice_tree(&mut server, &mut objects, &owner);
    let allowed = subdevice_tree(&mut server, &mut objects, &CALLER);
    let other = subdevice_tree(&mut server, &mut objects, &CALLER);
    let stranger = Caller {
        owner: 9,
        pid: 99,
        ..CALLER
    };
    let inherit =
        |server: &mut Server<4, 64>, objects: &mut AnyClass, target: u32, kind: u16, action: u8| {
            let mut p = [0u8; 12];
            p[0..4].copy_from_slice(&target.to_le_bytes());
            p[4..8].copy_from_slice(&ACCESS_DUP_OBJECT.to_le_bytes());
            p[8..10].copy_from_slice(&kind.to_le_bytes());
            p[10] = action;
            server.control(
                &owner,
                &Control {
                    client: root,
                    object: root,
                    cmd: 0xd04,
                    flags: 0,
                    params_size: 12,
                    pointer_nonnull: true,
                },
                &mut p,
                &EMPTY,
                objects,
                &mut UserWrites::default(),
            )
        };
    // the client shares with everyone; a plain CLIENT share on the subdevice replaces that for it, not for its parent
    assert_eq!(inherit(&mut server, &mut objects, 0, 1, 0), status::OK);
    assert!(server.may_dup_from(&stranger, other, root, 0x101));
    assert_eq!(
        server.share_resource(&owner, root, 0x101, allowed, 3, 0, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, allowed, root, 0x101));
    assert!(!server.may_dup_from(&stranger, other, root, 0x101));
    assert!(server.may_dup_from(&stranger, other, root, 0x100));
    // a REQUIRE naming `allowed` on the client; the device's first COMPOSE copies it with the ALL grant, so the
    // CLIENT grant composed for `other` is withheld as well
    assert_eq!(
        inherit(&mut server, &mut objects, allowed, 3, 6),
        status::OK
    );
    assert_eq!(
        server.share_resource(&owner, root, 0x100, other, 3, 4, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, allowed, root, 0x100));
    assert!(!server.may_dup_from(&stranger, other, root, 0x100));
    // the device's list now covers a new child that never shared, and the client object's handle shares as 0xd04
    assert_eq!(
        alloc_as(
            &mut server,
            &mut objects,
            &owner,
            (root, 0x100, 0x110, 0x90f1),
            &mut std::vec![0u8; resources::parameter_size(0x90f1, true).unwrap() as usize],
        )
        .0,
        status::OK
    );
    assert!(server.may_dup_from(&stranger, allowed, root, 0x110));
    assert!(!server.may_dup_from(&stranger, other, root, 0x110));
    assert_eq!(
        server.share_resource(&owner, root, root, 0, 1, 0, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(server
        .share_list(root)
        .is_some_and(|l| l.entries().count() == 1));
}

/// Objects that give every client they create the OS security token of effective uid `.1` (`osGetSecurityToken`).
struct WithEuid(AnyClass, u32);
impl Objects for WithEuid {
    fn construct(
        &mut self,
        object: &ObjectRef,
        descriptor: &'static ResourceDescriptor,
        params: &mut [u8],
        scope: &Scope,
    ) -> NvStatus {
        self.0.construct(object, descriptor, params, scope)
    }
    fn destruct(&mut self, object: &ObjectRef) {
        self.0.destruct(object);
    }
    fn control(
        &mut self,
        caller: &Caller,
        object: &ObjectRef,
        method: &ControlMethod,
        params: &mut [u8],
    ) -> NvStatus {
        self.0.control(caller, object, method, params)
    }
    fn caller_euid(&self) -> u32 {
        self.1
    }
}

fn with_euid(euid: u32) -> WithEuid {
    WithEuid(
        AnyClass {
            destroyed: Vec::new(),
        },
        euid,
    )
}

fn client_of<O: Objects>(server: &mut Server<4, 64>, objects: &mut O, who: &Caller) -> u32 {
    let (st, root) = alloc_as(server, objects, who, (0, 0, 0, 0x41), &mut []);
    assert_eq!(st, status::OK);
    root
}

// RS_SHARE_TYPE_PID compares the processes that created the source and the destination client
// (`cliresShareCallback_IMPL`, client_resource.c:217-231), not the calling one: a file passed to another process
// keeps the client it created, and with it the client's process. With no destination client (a kernel one) the
// calling process counts.
#[test]
fn a_pid_policy_compares_the_processes_that_created_the_two_clients() {
    let mut server = Server::<4, 64>::new();
    let mut objects = AnyClass {
        destroyed: Vec::new(),
    };
    let creator = Caller {
        owner: 7,
        pid: 200,
        ..CALLER
    };
    let src = subdevice_tree(&mut server, &mut objects, &creator);
    let passed = Caller {
        owner: 8,
        pid: 200,
        ..CALLER
    };
    let dst = client_of(&mut server, &mut objects, &passed);
    let receiver = Caller { pid: 300, ..passed };
    let own = client_of(&mut server, &mut objects, &receiver);
    // the server's default list: one PID policy of the dup right (sharing.c:346-353)
    assert!(server.may_dup_from(&receiver, dst, src, 0x101));
    assert!(!server.may_dup_from(&receiver, own, src, 0x101));
    assert_eq!(
        server.may_share(&receiver, src, 0x101),
        Err(status::INSUFFICIENT_PERMISSIONS)
    );
}

// RS_SHARE_TYPE_OS_SECURITY_TOKEN matches a destination client whose token has the source token's effective uid or
// process (`osValidateClientTokens`, os.c:3907-3931); a client with no token matches nothing.
#[test]
fn an_os_security_token_policy_matches_the_uid_or_the_process_of_the_token() {
    let mut server = Server::<4, 64>::new();
    let creator = Caller {
        owner: 7,
        pid: 200,
        ..CALLER
    };
    let src = subdevice_tree(&mut server, &mut with_euid(1000), &creator);
    let stranger = Caller {
        owner: 9,
        pid: 300,
        ..CALLER
    };
    let same_user = client_of(&mut server, &mut with_euid(1000), &stranger);
    let other_user = client_of(&mut server, &mut with_euid(1001), &stranger);
    let no_token = client_of(&mut server, &mut with_euid(NO_EUID), &stranger);
    // a plain share leaves the token policy alone on the subdevice
    assert_eq!(
        server.share_resource(&creator, src, 0x101, 0, 2, 0, ACCESS_DUP_OBJECT),
        status::OK
    );
    assert!(server.may_dup_from(&stranger, same_user, src, 0x101));
    assert!(!server.may_dup_from(&stranger, other_user, src, 0x101));
    assert!(!server.may_dup_from(&stranger, no_token, src, 0x101));
    // a kernel destination compares with the calling process's token: its process, here
    assert_eq!(
        server.may_share(&stranger, src, 0x101),
        Err(status::INSUFFICIENT_PERMISSIONS)
    );
    // the creator's process, from another file: matched by the process, for a kernel destination too
    let same_process = Caller {
        owner: 9,
        pid: 200,
        ..CALLER
    };
    assert!(server.may_share(&same_process, src, 0x101).is_ok());
    // and with another known euid
    let mut server = Server::<4, 64>::new();
    let src = subdevice_tree(&mut server, &mut with_euid(1000), &creator);
    assert_eq!(
        server.share_resource(&creator, src, 0x101, 0, 2, 0, ACCESS_DUP_OBJECT),
        status::OK
    );
    let same_process_client = client_of(&mut server, &mut with_euid(1001), &same_process);
    assert!(server.may_dup_from(&stranger, same_process_client, src, 0x101));
}

// SMC_PARTITION and GPU policies follow the class of the shared object: a REQUIRE is met by one that is no
// GpuResource (resource.c:116-129); on a GpuResource, GPU matches a dup under the source's device, and with MIG not in
// use a SMC_PARTITION REQUIRE is met while any other SMC_PARTITION policy is a GPU one (gpu_resource.c:190-321).
#[test]
fn gpu_and_smc_partition_policies_follow_the_class_of_the_object() {
    let (mut server, mut objects, owner, root, b, _c, stranger) = share_fixture();
    // a context DMA (0x2) is an RmResource and no GpuResource; the subdevice (0x101) is a GpuResource
    let size = resources::parameter_size(0x2, true).unwrap() as usize;
    let mut params = std::vec![0u8; size];
    assert_eq!(
        alloc_as(
            &mut server,
            &mut objects,
            &owner,
            (root, 0x100, 0x200, 0x2),
            &mut params
        )
        .0,
        status::OK
    );
    let on_client = |server: &mut Server<4, 64>, kind: u16, action: u16| {
        server.share_resource(&owner, root, root, 0, kind, action, ACCESS_DUP_OBJECT)
    };
    let dup = |server: &Server<4, 64>, object: u32, same_device: bool| {
        server.may_dup_from_device(&stranger, b, root, object, same_device)
    };
    for kind in [5, 6] {
        // an ALL grant with a REQUIRE of the type composed on
        assert_eq!(on_client(&mut server, 1, 0), status::OK);
        assert_eq!(on_client(&mut server, kind, 6), status::OK);
        assert!(dup(&server, 0x200, false), "{kind}");
        assert_eq!(dup(&server, 0x101, false), kind == 5, "{kind}");
        assert!(dup(&server, 0x101, true), "{kind}");
        // the type as a grant
        assert_eq!(on_client(&mut server, kind, 0), status::OK);
        assert!(!dup(&server, 0x200, true), "{kind}");
        assert!(!dup(&server, 0x101, false), "{kind}");
        assert!(dup(&server, 0x101, true), "{kind}");
    }
}

// The NVOC id of an object is stored from the R580 descriptors under every interface, so its class is read from the
// R580 ancestry with a driver profile active too: 0x85b6 (0x11fe08), a GpuResource the profile's table does not name.
#[test]
fn a_gpu_policy_reads_the_class_of_the_object_from_the_stored_descriptor_under_a_profile() {
    use crate::rmapi::abi;
    let (mut server, mut objects, owner, root, b, _c, stranger) = share_fixture();
    assert_eq!(
        alloc_as(
            &mut server,
            &mut objects,
            &owner,
            (root, 0x101, 0x300, 0x85b6),
            &mut []
        )
        .0,
        status::OK
    );
    assert_eq!(
        server.share_resource(&owner, root, root, 0, 6, 0, ACCESS_DUP_OBJECT),
        status::OK
    );
    abi::set_thread_override(Some(abi::Abi::Gmc));
    let same = server.may_dup_from_device(&stranger, b, root, 0x300, true);
    let other = server.may_dup_from_device(&stranger, b, root, 0x300, false);
    abi::set_thread_override(None);
    assert!(same);
    assert!(!other);
}

#[test]
fn share_resource_validates_policy_args_before_object_lookup() {
    let (mut server, _objects, owner, root, b, _c, stranger) = share_fixture();
    let missing = 0xdead_beef;
    // Ownership check still runs first.
    assert_eq!(
        server.share_resource(&stranger, root, missing, 0, 99, 0x8, ACCESS_DUP_OBJECT),
        status::INVALID_CLIENT
    );
    // Invalid action, share_type, and zero non-revoke CLIENT target report INVALID_ARGUMENT
    // even when the object handle is absent.
    assert_eq!(
        server.share_resource(&owner, root, missing, 0, 1, 0x8, ACCESS_DUP_OBJECT),
        status::INVALID_ARGUMENT
    );
    assert_eq!(
        server.share_resource(
            &owner,
            root,
            missing,
            0,
            crate::rmapi::client::SHARE_TYPE_MAX,
            0,
            ACCESS_DUP_OBJECT
        ),
        status::INVALID_ARGUMENT
    );
    assert_eq!(
        server.share_resource(&owner, root, missing, 0, 99, 0, ACCESS_DUP_OBJECT),
        status::INVALID_ARGUMENT
    );
    assert_eq!(
        server.share_resource(&owner, root, missing, 0, 3, 0, ACCESS_DUP_OBJECT),
        status::INVALID_ARGUMENT
    );
    // Valid args on an absent handle still report OBJECT_NOT_FOUND (including a nonzero
    // nonexistent CLIENT target and a CLIENT revoke with target 0).
    assert_eq!(
        server.share_resource(&owner, root, missing, 0xc1d0_9999, 3, 0, ACCESS_DUP_OBJECT),
        status::OBJECT_NOT_FOUND
    );
    assert_eq!(
        server.share_resource(&owner, root, missing, 0, 3, 1, ACCESS_DUP_OBJECT),
        status::OBJECT_NOT_FOUND
    );
    // On an existing handle, a nonzero nonexistent CLIENT target still reports
    // INVALID_OBJECT_HANDLE, while a live target succeeds.
    assert_eq!(
        server.share_resource(&owner, root, 0x101, 0xc1d0_9999, 3, 0, ACCESS_DUP_OBJECT),
        status::INVALID_OBJECT_HANDLE
    );
    assert_eq!(
        server.share_resource(&owner, root, 0x101, b, 3, 0, ACCESS_DUP_OBJECT),
        status::OK
    );
}

/// Refused to every caller outside RM: INTERNAL, or none of PRIVILEGED, NON_PRIVILEGED and INTERNAL (kernel-only).
fn refused_outside_rm(flags: u32) -> bool {
    flags & 0x80 != 0 || flags & 0x8c == 0
}

/// `r620_refused_resized_control` is complete and exact against the closed tables: every control refused to callers
/// outside RM in the 580.178.04 table and in an R620 profile's table, whose size differs between them, is listed with
/// that profile's size, and every listed control is such a control in every R620 profile.
#[test]
fn r620_refused_resized_controls_match_the_profiles() {
    use crate::profile::PROFILES;
    use crate::rmapi::abi::{self, Abi};
    let r580 = abi::tables(Abi::R580).methods;
    let r620: Vec<_> = PROFILES.iter().filter(|p| p.major() >= 620).collect();
    assert!(r620.len() >= 2, "the R620 profiles are compiled in");
    // 4,104 bytes in 580.178.04 and 620.73.04, 4,112 in 620.85.02: a major names no one size (left out)
    const EXCLUDED: u32 = 0x2080_0ac6;
    let mut listed = 0;
    for old in r580 {
        let entry = r620_refused_resized_control(old.id);
        if entry.is_some() {
            listed += 1;
            assert!(refused_outside_rm(old.flags), "{:#x} 580 flags", old.id);
        }
        for prof in &r620 {
            let new = prof.tables.methods.iter().find(|m| m.id == old.id);
            let changed = new.is_some_and(|new| {
                refused_outside_rm(old.flags)
                    && refused_outside_rm(new.flags)
                    && new.param_size != old.param_size
            });
            if let Some(size) = entry {
                let new = new.unwrap_or_else(|| panic!("{:#x} not in {}", old.id, prof.version));
                assert!(
                    refused_outside_rm(new.flags),
                    "{:#x} {}",
                    old.id,
                    prof.version
                );
                assert_eq!(new.param_size, size, "{:#x} {}", old.id, prof.version);
                assert_ne!(old.param_size, size, "{:#x}", old.id);
            } else if changed && old.id != EXCLUDED {
                panic!(
                    "{:#x} changed size in {} and is not listed",
                    old.id, prof.version
                );
            }
        }
    }
    assert_eq!(listed, 31);
    assert_eq!(r620_refused_resized_control(EXCLUDED), None);
}

/// `NV2080_CTRL_CMD_INTERNAL_DISPLAY_GET_STATIC_INFO` (0x2080_0a01, INTERNAL) is 36 bytes in 580.178.04 and 32 in
/// 620 (`bFbRemapperEnabled` removed). Under the 580.178.04 interface the server takes both sizes from a user caller,
/// which is refused either way (the control node holds the size to the caller's release); a kernel caller, whose
/// block reaches the 580 handler, has the 580 size alone. Under the 620.85.02 profile only 32 is the size.
#[test]
fn internal_display_static_info_size_follows_the_interface() {
    use crate::profile::{self, v620_85_02};
    use crate::rmapi::abi::{self, Abi};
    const CMD: u32 = 0x2080_0a01;
    let kernel = Caller {
        owner: KERNEL_MODESET_OWNER,
        ..CALLER
    };
    let mut server = Server::<4, 64>::new();
    let mut objects = Reached(0);
    let user_root = subdevice_tree(&mut server, &mut objects, &CALLER);
    let mut kernel_server = Server::<4, 64>::new();
    let kernel_root = subdevice_tree(&mut kernel_server, &mut objects, &kernel);
    objects.0 = 0;

    abi::set_thread_override(Some(Abi::R580));
    let r580 = [32, 36, 40].map(|size| {
        (
            subdevice_control(&mut server, &mut objects, &CALLER, user_root, CMD, size),
            subdevice_control(
                &mut kernel_server,
                &mut objects,
                &kernel,
                kernel_root,
                CMD,
                size,
            ),
        )
    });
    let r580_reached = objects.0;
    profile::set_thread_override(Some(Some(&v620_85_02::PROFILE)));
    abi::set_thread_override(Some(Abi::Gmc));
    let gmc = [32, 36]
        .map(|size| subdevice_control(&mut server, &mut objects, &CALLER, user_root, CMD, size));
    abi::set_thread_override(None);
    profile::set_thread_override(None);

    assert_eq!(
        r580,
        [
            (status::NOT_SUPPORTED, status::INVALID_ARGUMENT),
            (status::NOT_SUPPORTED, status::OK),
            (status::INVALID_ARGUMENT, status::INVALID_ARGUMENT),
        ]
    );
    // only the 36-byte kernel call reached the object layer
    assert_eq!(r580_reached, 1);
    assert_eq!(gmc, [status::NOT_SUPPORTED, status::INVALID_ARGUMENT]);
    assert_eq!(objects.0, 1);
}

fn client_control(
    server: &mut Server<4, 64>,
    who: &Caller,
    root: u32,
    cmd: u32,
    params: &mut [u8],
) -> NvStatus {
    let control = Control {
        client: root,
        object: root,
        cmd,
        flags: 0,
        params_size: params.len() as u32,
        pointer_nonnull: true,
    };
    server.control(
        who,
        &control,
        params,
        &EMPTY,
        &mut NoObjects,
        &mut UserWrites::default(),
    )
}

fn handle_info(
    server: &mut Server<4, 64>,
    root: u32,
    object: u32,
    index: u32,
) -> (NvStatus, Vec<u8>) {
    let mut params = std::vec![0xa5u8; 16];
    params[0..4].copy_from_slice(&object.to_le_bytes());
    params[4..8].copy_from_slice(&index.to_le_bytes());
    let st = client_control(server, &CALLER, root, 0xd02, &mut params);
    (st, params)
}

/// `cliresCtrlCmdClientGetHandleInfo_IMPL` (620.85.02 `client_resource.c:5620-5649`): the object is looked up in
/// the calling client; PARENT writes the parent handle (0 for the client) into the low word of `data`, CLASSID the
/// external class as a u64.
#[test]
fn client_get_handle_info_reports_parent_and_class() {
    let mut server: Server<4, 64> = Server::new();
    let root = subdevice_tree(&mut server, &mut Reached(0), &CALLER);
    let word =
        |params: &[u8], at: usize| u32::from_le_bytes(params[at..at + 4].try_into().unwrap());
    let (st, params) = handle_info(&mut server, root, 0xa5a5_a5a5, 1);
    assert_eq!(st, status::OBJECT_NOT_FOUND);
    assert!(params[8..].iter().all(|byte| *byte == 0xa5));
    for (object, parent) in [(0x101, 0x100), (0x100, root), (root, 0)] {
        let (st, params) = handle_info(&mut server, root, object, 1);
        assert_eq!(st, status::OK, "{object:#x}");
        assert_eq!(word(&params, 8), parent, "{object:#x}");
        assert_eq!(
            word(&params, 12),
            0xa5a5_a5a5,
            "{object:#x}: hResult is the low word"
        );
    }
    for (object, class) in [(0x101, 0x2080u64), (0x100, 0x80), (root, 0x41)] {
        let (st, params) = handle_info(&mut server, root, object, 2);
        assert_eq!(st, status::OK, "{object:#x}");
        assert_eq!(u64::from_le_bytes(params[8..16].try_into().unwrap()), class);
    }
    for index in [0, 3, 0xa5a5_a5a5] {
        let (st, params) = handle_info(&mut server, root, 0x101, index);
        assert_eq!(st, status::INVALID_ARGUMENT, "index {index:#x}");
        assert!(params[8..].iter().all(|byte| *byte == 0xa5));
    }
}

/// `cliresCtrlCmdClientGetChildHandle_IMPL` (620.85.02 `client_resource.c:5757-5780`): the first direct child of
/// the NVOC class, else OBJECT_NOT_FOUND with `hObject` left alone.
#[test]
fn client_get_child_handle_finds_a_direct_child_by_nvoc_class() {
    let mut server: Server<4, 64> = Server::new();
    let root = subdevice_tree(&mut server, &mut Reached(0), &CALLER);
    let internal = |class: u32| resources::lookup(class).unwrap().internal_class;
    let size = resources::parameter_size(0x2080, true).unwrap() as usize;
    let (st, _) = alloc_as(
        &mut server,
        &mut Reached(0),
        &CALLER,
        (root, 0x100, 0x99, 0x2080),
        &mut std::vec![0u8; size],
    );
    assert_eq!(st, status::OK);
    for (parent, class_id, expected, found) in [
        (0xa5a5_a5a5, internal(0x80), status::OBJECT_NOT_FOUND, None),
        (root, internal(0x80), status::OK, Some(0x100u32)),
        // the lowest handle of the class
        (0x100, internal(0x2080), status::OK, Some(0x99)),
        // only direct children
        (root, internal(0x2080), status::OBJECT_NOT_FOUND, None),
        // the NVOC class, not the external one
        (root, 0x80, status::OBJECT_NOT_FOUND, None),
    ] {
        let mut params = std::vec![0xa5u8; 12];
        params[0..4].copy_from_slice(&parent.to_le_bytes());
        params[4..8].copy_from_slice(&class_id.to_le_bytes());
        let st = client_control(&mut server, &CALLER, root, 0xd05, &mut params);
        assert_eq!(st, expected, "{parent:#x} {class_id:#x}");
        let handle = u32::from_le_bytes(params[8..12].try_into().unwrap());
        assert_eq!(
            handle,
            found.unwrap_or(0xa5a5_a5a5),
            "{parent:#x} {class_id:#x}"
        );
    }
}

/// A resource the server inserts itself (`alloc_internal_resource`: SEMAPHORE_SURFACE REF_MEMORY's dup of the
/// semaphore memory, `semsurfCtrlCmdRefMemory_IMPL`, 620.85.02 `sem_surf.c:1005-1030`, a `DupObject` that keeps
/// the source's NVOC class) carries the NVOC class of its external class, so GET_CHILD_HANDLE (0xd05) finds it by
/// that id under either interface, and an external class it has no descriptor for is refused.
#[test]
fn internal_resource_is_found_by_its_nvoc_class() {
    use crate::rmapi::abi;
    for abi in [abi::Abi::R580, abi::Abi::Gmc] {
        abi::set_thread_override(Some(abi));
        let mut server: Server<4, 64> = Server::new();
        let root = subdevice_tree(&mut server, &mut Reached(0), &CALLER);
        for (index, class) in [0x3eu32, 0x3f, 0x40, 0x50a0, 0x71].into_iter().enumerate() {
            let nvoc = resources::lookup(class).unwrap().internal_class;
            let mut handle = 0x5000 + index as u32;
            assert!(server
                .alloc_internal_resource(root, 0x100, &mut handle, class)
                .is_ok());
            assert_eq!(
                server.resource_meta(root, handle),
                Some((class, nvoc, false)),
                "{abi:?} {class:#x}"
            );
            let mut params = std::vec![0xa5u8; 12];
            params[0..4].copy_from_slice(&0x100u32.to_le_bytes());
            params[4..8].copy_from_slice(&nvoc.to_le_bytes());
            let st = client_control(&mut server, &CALLER, root, 0xd05, &mut params);
            assert_eq!(st, status::OK, "{abi:?} {class:#x}");
            assert_eq!(
                u32::from_le_bytes(params[8..12].try_into().unwrap()),
                handle,
                "{abi:?} {class:#x}"
            );
        }
        let mut handle = 0x5100;
        assert_eq!(
            server
                .alloc_internal_resource(root, 0x100, &mut handle, 0xdead)
                .err(),
            Some(status::INVALID_CLASS)
        );
        assert_eq!(server.resource_meta(root, 0x5100), None);
        abi::set_thread_override(None);
    }
}

/// `cliresCtrlCmdSystemGetPrivilegedStatus_IMPL` (620.85.02 `client_resource.c:5116-5146`): PRIV_USER (1) from
/// administrator up, KERNEL_HANDLE (2) for the kernel, PRIV_HANDLE (4) for an administrator's client that is not
/// `NV01_ROOT_NON_PRIV`.
#[test]
fn privileged_status_follows_the_caller_and_the_client_class() {
    let admin = Caller {
        admin: true,
        ..CALLER
    };
    let kernel = Caller {
        owner: KERNEL_MODESET_OWNER,
        ..CALLER
    };
    for (who, class, expected) in [
        (CALLER, 0x41u32, 0u8),
        (CALLER, 0x1, 0),
        (admin, 0x41, 5),
        (admin, 0x0, 5),
        (admin, 0x1, 1),
        (kernel, 0x41, 7),
        (kernel, 0x1, 3),
    ] {
        let mut server: Server<4, 64> = Server::new();
        let (st, root) = alloc_as(&mut server, &mut NoObjects, &who, (0, 0, 0, class), &mut []);
        assert_eq!(st, status::OK);
        let mut flags = [0xa5u8; 1];
        assert_eq!(
            client_control(&mut server, &who, root, 0x135, &mut flags),
            status::OK
        );
        assert_eq!(
            flags,
            [expected],
            "class {class:#x} admin {} kernel {}",
            who.admin,
            who.is_kernel()
        );
    }
}

/// 0x100 is `RMCTRL_FLAGS_API_LOCK_READONLY`, 0x40 `ROUTE_TO_PHYSICAL`, 0x40_0000 `NO_API_LOCK`.
#[test]
fn parked_controls_are_under_stocks_read_lock() {
    use crate::rmapi::{control_table::METHODS, server::PARKED_CONTROLS};
    for cmd in PARKED_CONTROLS {
        let mut methods = METHODS.iter().filter(|m| m.id == cmd).peekable();
        assert!(methods.peek().is_some(), "{cmd:#x}");
        assert!(
            methods.all(|m| m.flags & 0x140 != 0 && m.flags & 0x40_0000 == 0),
            "{cmd:#x}"
        );
    }
}
