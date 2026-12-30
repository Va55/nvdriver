//! Independent byte accounting for the client heap, exercised against the host allocator.

extern crate std;

use std::collections::BTreeMap;
use std::ops::Range;
use std::vec::Vec;

use super::channel::NoEngine;
use super::memory::tests::{make_video_block, video_object_with_page};
use super::memory::{
    Backing, ClientVramBytes, ClientVramPublication, Extent, NoOs, Object, Table, VideoRegion,
    FLAG_FIXED, PAGE_4K, PARAMS,
};

#[path = "../../../../tools/bench_client_vram.rs"]
mod bench_client_vram;

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Snapshot {
    effective: u64,
    heap: u64,
    used: u64,
    free: u64,
    largest: u64,
    largest_base: u64,
    reserved: u64,
}

impl Snapshot {
    fn valid(self) -> bool {
        self.largest <= self.free
            && self.free.checked_add(self.used) == Some(self.heap)
            && self.heap.checked_add(self.reserved) == Some(self.effective)
    }
}

/// Sweep changes in the number of owners at byte boundaries. The ranges come
/// from the workload, independently of the allocator's extent traversal.
fn client_bytes(effective: u64, heap: Range<u64>, owners: &[Range<u64>]) -> Snapshot {
    assert!(heap.start < heap.end);
    let size = heap.end - heap.start;
    let mut boundaries = BTreeMap::from([(heap.start, 0i64), (heap.end, 0)]);
    for owner in owners {
        let start = owner.start.max(heap.start);
        let end = owner.end.min(heap.end);
        if start < end {
            *boundaries.entry(start).or_default() += 1;
            *boundaries.entry(end).or_default() -= 1;
        }
    }
    let mut result = Snapshot {
        effective,
        heap: size,
        used: 0,
        free: 0,
        largest: 0,
        largest_base: heap.start,
        reserved: effective
            .checked_sub(size)
            .expect("heap exceeds effective capacity"),
    };
    let mut depth = 0;
    let mut previous = heap.start;
    let mut gap_start = heap.start;
    for (boundary, change) in boundaries {
        let bytes = boundary - previous;
        if depth == 0 {
            result.free += bytes;
            let gap = boundary - gap_start;
            if gap > result.largest {
                result.largest = gap;
                result.largest_base = gap_start;
            }
        } else {
            result.used += bytes;
            gap_start = boundary;
        }
        depth += change;
        previous = boundary;
    }
    assert_eq!(depth, 0);
    assert!(result.valid());
    result
}

fn check_table(
    table: &mut Table,
    gpu: u32,
    effective: u64,
    heap: Range<u64>,
    owners: &[Range<u64>],
) -> Snapshot {
    let (base, last) = (heap.start, heap.end - 1);
    let expected = client_bytes(effective, heap, owners);
    let actual = table
        .video_heap_stats_with_base_and_engine(&mut NoEngine, gpu, Extent { base, last })
        .unwrap();
    assert_eq!(
        actual,
        (expected.used, expected.largest, expected.largest_base)
    );
    assert_eq!(
        table.client_vram_bytes(&NoEngine, gpu, effective, Extent { base, last }),
        Some(ClientVramBytes {
            effective_total: expected.effective,
            heap_total: expected.heap,
            heap_free: expected.free,
            largest_free: expected.largest,
        }),
    );
    expected
}

fn video_object(gpu: u32, client: u32, handle: u32, range: Range<u64>) -> Object {
    video_object_with_page(
        gpu,
        client,
        handle,
        range.start,
        range.end - range.start,
        0,
        PAGE_4K,
    )
}

fn vram_request(bytes: u64, physicality: u32, fixed: Option<u64>) -> [u8; PARAMS] {
    let mut params = make_video_block(bytes, physicality, 0, 0);
    if let Some(offset) = fixed {
        crate::le::idx::put_u32(&mut params, 8, FLAG_FIXED);
        crate::le::idx::put_u64(&mut params, 80, offset);
    }
    params
}

#[test]
fn replays_gv100_lifecycle_against_rm_and_nvos32() {
    // The benchmark source specifies the allocation sizes and order, including
    // holes A and C. The capture records totals and the largest gap's base.
    // It did not log individual physical offsets. These are reconstructed
    // contiguous placements whose gap sizes and bases must match the capture.
    const PHASES: [(&str, u32, u32); 9] = [
        ("idle_baseline", 0, 1),
        ("step_alloc_1", 0b0001, 1),
        ("step_alloc_2", 0b0011, 1),
        ("step_alloc_3", 0b0111, 1),
        ("step_alloc_4", 0b1111, 1),
        ("partial_free_AC_fragmented", 0b1010, 1),
        ("explicit_free_all_reclaimed", 0, 1),
        ("before_sigkill_child_holding", 0b1010, 2),
        ("after_sigkill_reclaimed", 0, 2),
    ];
    const CARDS: [(&str, u32, u64, u64, u64); 2] = [
        ("quadro", 1, 32_768 * MIB, 32_492 * MIB, 512 * MIB),
        ("tesla", 2, 16_384 * MIB, 16_140 * MIB, 256 * MIB),
    ];
    let mut records = include_str!("../../tests/data/gv100_client_vram.csv")
        .lines()
        .skip(1);
    let mut table: Table = Table::new();
    let mut previous = 0;
    for (phase, active, client) in PHASES {
        for (card, gpu, effective, heap, chunk) in CARDS {
            if phase == "after_sigkill_reclaimed" {
                table.remove_client_gpu(&mut NoOs, client, gpu);
            }
            let mut owners = Vec::new();
            for block in 0..4 {
                let bit = 1 << block;
                let handle = block + 1;
                let start = u64::from(block) * chunk;
                let range = start..start + chunk;
                if active & bit != 0 {
                    owners.push(range.clone());
                    if previous & bit == 0 {
                        table
                            .insert(video_object(gpu, client, 4 * gpu + handle, range))
                            .unwrap();
                    }
                } else if previous & bit != 0 && phase != "after_sigkill_reclaimed" {
                    table.remove(client, 4 * gpu + handle).unwrap();
                }
            }

            let expected = check_table(&mut table, gpu, effective, 0..heap, &owners);
            let mut record = records.next().unwrap().split(',');
            assert_eq!(record.next(), Some(phase));
            assert_eq!(record.next(), Some(card));
            let mut captured: Vec<u64> = record.map(|field| field.parse().unwrap()).collect();
            for value in &mut captured[..8] {
                *value = value.checked_mul(KIB).unwrap();
            }
            assert_eq!(
                captured,
                [
                    expected.effective,
                    expected.heap,
                    expected.free,
                    expected.used,
                    expected.reserved,
                    expected.largest,
                    0,
                    expected.largest_base,
                    expected.heap,
                    expected.free,
                    expected.used,
                    expected.largest,
                    expected.used,
                ],
                "{card} {phase}"
            );
            if phase == "idle_baseline" {
                assert_eq!(expected.used, 0);
                // Subtracting free from effective would bill the reserved bytes.
                let wrong = Snapshot {
                    used: effective - expected.free,
                    ..expected
                };
                assert_eq!(wrong.used, expected.reserved);
                assert!(!wrong.valid());
            }
        }
        previous = active;
    }
    assert_eq!(records.next(), None);
}

#[test]
fn ad102_keeps_rm_aggregate_separate_from_client_bounds() {
    // Same RTX 4090 client bounds and reported R580 PMA total as the kernel
    // gsp_route fixture. Here effective capacity is a separate fixture input.
    const EFFECTIVE: u64 = 24_564 * MIB;
    const RM_PMA: u64 = 25_250_627_584;
    let heap = 0x0612_0000..0x5_da80_0000;
    let mut table: Table = Table::new();
    let idle = check_table(&mut table, 1, EFFECTIVE, heap.clone(), &[]);
    assert_eq!(idle.heap, 24_451_968 * KIB);
    assert_eq!(idle.used, 0);
    assert_eq!(RM_PMA - idle.heap, 202 * MIB);
    assert!(!Snapshot {
        used: RM_PMA - idle.free,
        ..idle
    }
    .valid());

    let allocation = heap.start..heap.start + PAGE_4K;
    table
        .insert(video_object(1, 1, 1, allocation.clone()))
        .unwrap();
    let loaded = check_table(&mut table, 1, EFFECTIVE, heap, &[allocation]);
    assert_eq!(loaded.used, PAGE_4K);
    assert_eq!(loaded.reserved, idle.reserved);
}

#[test]
fn backing_lifetime_counts_each_physical_byte_once() {
    const GPU: u32 = 1;
    let heap = 0..16 * MIB;
    let effective = 20 * MIB;
    let blocker = 4 * MIB..8 * MIB;
    let mut table: Table = Table::new();
    table
        .insert(video_object(GPU, 1, 1, blocker.clone()))
        .unwrap();
    let mut params = vram_request(10 * MIB, 3, None);
    let region = VideoRegion {
        base: heap.start,
        last: heap.end - 1,
    };
    let grant = table
        .video_alloc_for_arch(GPU, &mut params, &region, false)
        .unwrap();
    assert_ne!(grant.scatter_id, 0);

    let mut original = video_object(GPU, 1, 2, 0..grant.size);
    original.backing = Backing::Video {
        offset: grant.offset,
        bytes: grant.size,
        page: grant.page,
        pte_kind: grant.pte_kind,
        scatter_id: grant.scatter_id,
    };
    // A duplicate and an FD-imported alias reach the table with the same
    // backing. Exercise the accounting boundary without requiring an FD.
    table.insert(original).unwrap();
    table
        .insert(Object {
            client: 2,
            duped: true,
            ..original
        })
        .unwrap();
    assert!(table.pin_export(GPU, original.backing));
    table
        .insert(Object {
            client: 3,
            duped: true,
            ..original
        })
        .unwrap();
    let cpu_pin = table.reserve_cpu_map_pin().unwrap();
    table.commit_cpu_map_pin(cpu_pin, 4, GPU, original.backing);

    let occupied = [blocker.clone(), 0..4 * MIB, 8 * MIB..14 * MIB];
    check_table(&mut table, GPU, effective, heap.clone(), &occupied);
    let mut over_limit = vram_request(3 * MIB, 3, None);
    assert!(table
        .video_alloc_for_arch(GPU, &mut over_limit, &region, false)
        .is_err());
    let limited = check_table(&mut table, GPU, 12 * MIB, heap.start..11 * MIB, &occupied);
    assert_eq!(
        (limited.free, limited.largest, limited.reserved),
        (0, 0, MIB)
    );
    check_table(&mut table, GPU, effective, heap.clone(), &occupied);

    table.remove(1, 2).unwrap();
    for client in [2, 3] {
        table.remove_client_gpu(&mut NoOs, client, GPU);
        check_table(&mut table, GPU, effective, heap.clone(), &occupied);
    }
    table.unpin_export(GPU, original.backing);
    check_table(&mut table, GPU, effective, heap.clone(), &occupied);
    table.release_cpu_map_pins(4, &mut NoEngine);
    check_table(&mut table, GPU, effective, heap, &[blocker]);
}

#[test]
fn scrub_and_quarantine_have_distinct_accounting_lifetimes() {
    const GPU: u32 = 1;
    const PEER: u32 = 2;
    let heap = 0..8 * PAGE_4K;
    let effective = 9 * PAGE_4K;
    let held = 0..PAGE_4K;
    let live = 3 * PAGE_4K..4 * PAGE_4K;
    let mut table: Table = Table::new();
    table.insert(video_object(GPU, 1, 1, live.clone())).unwrap();
    table
        .insert(video_object(PEER, 1, 2, live.clone()))
        .unwrap();
    assert!(table.arm_scrub(GPU));
    assert!(table.mark_scrubbing(GPU, PAGE_4K, PAGE_4K, 8));
    // A quarantined BAR1 translation can still reach freed frames. The table
    // retains the pinned extent until hardware release is confirmed.
    assert!(table.mark_pinned(GPU, held.start, held.end - held.start));
    assert_eq!(table.scrub_pending(GPU), 2);
    let before = check_table(
        &mut table,
        GPU,
        effective,
        heap.clone(),
        &[live.clone(), held.clone()],
    );
    table.collect_scrubbed(GPU, 8);
    assert_eq!(table.scrub_pending(GPU), 1);
    assert_eq!(
        check_table(
            &mut table,
            GPU,
            effective,
            heap.clone(),
            &[live.clone(), held]
        ),
        before
    );

    let (slot, _) = table.next_pinned_span(GPU, 0).unwrap();
    table.clear_scrub_span(slot);
    check_table(
        &mut table,
        GPU,
        effective,
        heap.clone(),
        std::slice::from_ref(&live),
    );

    // Mock GPU loss by retiring the affected client's entries for one GPU.
    // The peer has the same physical offset and must keep its own charge.
    table.remove_client_gpu(&mut NoOs, 1, GPU);
    check_table(&mut table, GPU, effective, heap.clone(), &[]);
    check_table(&mut table, PEER, effective, heap, &[live]);
}

#[test]
fn client_vram_snapshot_follows_local_edits_and_relayout() {
    let mut table: Table = Table::new();
    let mut owners = [None; 64];
    let mut state = 17u32;
    const LIMIT: u64 = 256;
    let mut heap = 7..231;
    check_table(&mut table, 1, LIMIT, heap.clone(), &[]);
    for turn in 0..1200 {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        let slot = (state >> 16) as usize % owners.len();
        if owners[slot].take().is_some() {
            table.remove(3, slot as u32 + 1).unwrap();
        } else {
            let base = u64::from(state & 0xff);
            let end = (base + 1 + u64::from((state >> 8) & 31)).min(LIMIT);
            table
                .insert(video_object(1, 3, slot as u32 + 1, base..end))
                .unwrap();
            owners[slot] = Some((base, end));
        }
        if turn % 113 == 0 {
            heap = if heap.start == 7 { 2..255 } else { 7..231 };
        }
        let ranges: Vec<_> = owners
            .iter()
            .flatten()
            .map(|&(base, end)| base..end)
            .collect();
        check_table(&mut table, 1, LIMIT, heap.clone(), &ranges);
    }
    assert!(table
        .client_vram_bytes(&NoEngine, 1, 10, Extent { base: 0, last: 10 })
        .is_none());
    assert!(table
        .client_vram_bytes(
            &NoEngine,
            1,
            LIMIT,
            Extent {
                base: 0,
                last: u64::MAX
            }
        )
        .is_none());
}

#[test]
fn client_vram_snapshot_keeps_deferred_pins_until_release() {
    let mut table: Table = Table::new();
    let heap = 0..16 * PAGE_4K;
    let live = 6 * PAGE_4K..8 * PAGE_4K;
    table.insert(video_object(1, 1, 1, live.clone())).unwrap();
    let pin_ranges = [
        12 * PAGE_4K..13 * PAGE_4K,
        2 * PAGE_4K..3 * PAGE_4K,
        4 * PAGE_4K..7 * PAGE_4K,
        5 * PAGE_4K..7 * PAGE_4K,
    ];
    for pin in &pin_ranges {
        assert!(table.mark_pinned(1, pin.start, pin.end - pin.start));
    }
    let mut owners = Vec::from(pin_ranges);
    owners.push(live);
    check_table(&mut table, 1, heap.end, heap.clone(), &owners);
    table.remove_client_gpu(&mut NoOs, 1, 1);
    owners.pop();
    check_table(&mut table, 1, heap.end, heap.clone(), &owners);
    while let Some((slot, _)) = table.next_pinned_span(1, 0) {
        table.clear_scrub_span(slot);
    }
    check_table(&mut table, 1, heap.end, heap, &[]);
}

#[test]
fn client_vram_publication_is_coherent_across_exit_and_rebind() {
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Barrier,
    };
    use std::thread;

    let snapshot = ClientVramPublication::empty();
    let current = AtomicU64::new(1);
    let accepted = AtomicU64::new(0);
    let started = Barrier::new(3);
    let capacity = |generation| generation * 64;
    let region = Extent { base: 0, last: 63 };
    let mut table: Table = Table::new();

    thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                started.wait();
                let mut previous = 0;
                loop {
                    let generation = current.load(Ordering::Acquire);
                    if generation == 0 {
                        break;
                    }
                    if let Some(value) = snapshot.read(generation) {
                        assert!(value.revision >= previous);
                        assert_eq!(value.revision & 1, 0);
                        assert_eq!(value.bytes.effective_total, capacity(generation));
                        assert_eq!(value.bytes.heap_total, 64);
                        assert!(matches!(value.bytes.heap_free, 48 | 64));
                        assert_eq!(value.bytes.heap_free, value.bytes.largest_free);
                        previous = value.revision;
                        accepted.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
        started.wait();
        for generation in 1..=256 {
            current.store(generation, Ordering::Release);
            for _ in 0..16 {
                table.insert(video_object(1, 3, 1, 0..16)).unwrap();
                let busy = table
                    .client_vram_bytes(&NoEngine, 1, capacity(generation), region)
                    .unwrap();
                snapshot.commit(generation, Some(busy));
                assert_eq!(snapshot.read(generation).unwrap().bytes, busy);
                if generation == 1 {
                    while accepted.load(Ordering::Relaxed) == 0 {
                        thread::yield_now();
                    }
                }
                table.remove_client_gpu(&mut NoOs, 3, 1);
                let idle = table
                    .client_vram_bytes(&NoEngine, 1, capacity(generation), region)
                    .unwrap();
                snapshot.commit(generation, Some(idle));
                assert_eq!(snapshot.read(generation).unwrap().bytes, idle);
            }
            snapshot.commit(0, None);
            assert!(snapshot.read(generation).is_none());
            table.drop_video_cache(1);
        }
        current.store(0, Ordering::Release);
    });
}
