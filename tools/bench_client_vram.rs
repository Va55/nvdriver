//! Host-only measurements of the allocator and a shared userspace mutex.
//!
//! Run in release mode with `cargo test -p nv-rs-core --release --lib
//! benchmark_client_vram -- --ignored --nocapture`.

use super::std::sync::{Barrier, Mutex, OnceLock};
use super::std::thread;
use super::std::time::{Duration, Instant};
use super::std::{println, vec::Vec};
use super::{client_bytes, video_object, vram_request, Extent, Snapshot, Table, VideoRegion, MIB};

const HEAP_BYTES: u64 = 16 * 1024 * MIB;
const CHURN_AT: u64 = HEAP_BYTES - 2 * MIB;
const CHURN_SIZE: u64 = MIB;
const REGION: VideoRegion = VideoRegion {
    base: 0,
    last: HEAP_BYTES - 1,
};
const EXTENT: Extent = Extent {
    base: REGION.base,
    last: REGION.last,
};
const WINDOW: Duration = Duration::from_millis(250);
const STATIC_READS: usize = 1000;

struct Timing {
    wall: Duration,
    wait: Duration,
    hold: Duration,
}

struct Heap {
    table: Table,
    writer_live: [bool; 2],
    expected: [Snapshot; 2],
}

fn measure<T>(heap: &Mutex<Heap>, op: impl FnOnce(&mut Heap) -> T) -> (T, Timing) {
    let before = Instant::now();
    let mut locked = heap.lock().unwrap();
    let acquired = Instant::now();
    let result = op(&mut locked);
    let complete = Instant::now();
    drop(locked);
    (
        result,
        Timing {
            wall: before.elapsed(),
            wait: acquired - before,
            hold: complete - acquired,
        },
    )
}

fn query(heap: &Mutex<Heap>, card: usize) -> Timing {
    let ((answer, expected), timing) = measure(heap, |heap| {
        let answer = heap
            .table
            .video_heap_stats_with_base(card as u32 + 1, EXTENT);
        (answer, heap.expected[usize::from(heap.writer_live[card])])
    });
    assert_eq!(
        answer.unwrap(),
        (expected.used, expected.largest, expected.largest_base)
    );
    timing
}

fn churn(heap: &Mutex<Heap>, card: usize) -> Timing {
    let gpu = card as u32 + 1;
    let mut request = vram_request(CHURN_SIZE, 0, Some(CHURN_AT));
    let object = video_object(gpu, 3, gpu, CHURN_AT..CHURN_AT + CHURN_SIZE);
    let start = Instant::now();
    let (_, alloc) = measure(heap, |heap| {
        let grant = heap
            .table
            .video_alloc_for_arch(gpu, &mut request, &REGION, false)
            .unwrap();
        assert_eq!(
            (grant.offset, grant.size, grant.scatter_id),
            (CHURN_AT, CHURN_SIZE, 0)
        );
        heap.table.insert(object).unwrap();
        heap.writer_live[card] = true;
    });
    let (_, free) = measure(heap, |heap| {
        heap.table.remove(3, gpu).unwrap();
        heap.writer_live[card] = false;
    });
    Timing {
        wall: start.elapsed(),
        wait: alloc.wait + free.wait,
        hold: alloc.hold + free.hold,
    }
}

fn emit(
    objects: u32,
    mode: &str,
    role: &str,
    thread: usize,
    elapsed: Duration,
    timings: &[Timing],
) {
    assert!(!timings.is_empty(), "{mode} {role} {thread}");
    for (metric, read) in [
        ("wall", (|t: &Timing| t.wall) as fn(&Timing) -> Duration),
        ("lock_wait", |t: &Timing| t.wait),
        ("lock_hold", |t: &Timing| t.hold),
    ] {
        let mut samples: Vec<_> = timings.iter().map(read).collect();
        samples.sort_unstable();
        let pct = |p: usize| samples[(samples.len() * p).div_ceil(100) - 1].as_nanos();
        println!(
            "{objects},{mode},{role},{thread},{metric},{},{},{},{},{},{},{:.0}",
            samples.len(),
            elapsed.as_nanos(),
            pct(50),
            pct(95),
            pct(99),
            samples.last().unwrap().as_nanos(),
            samples.len() as f64 / elapsed.as_secs_f64(),
        );
    }
}

fn check_churn(heap: &Mutex<Heap>, objects: u32, mode: &str, readers: usize, alternating: bool) {
    let barrier = Barrier::new(2 + readers);
    let started = OnceLock::new();
    thread::scope(|scope| {
        let workers: Vec<_> = (0..2 + readers)
            .map(|index| {
                let (barrier, started) = (&barrier, &started);
                scope.spawn(move || {
                    let mut timings = Vec::with_capacity(8192);
                    barrier.wait();
                    let start = *started.get_or_init(Instant::now);
                    while start.elapsed() < WINDOW {
                        let timing = if index < 2 {
                            churn(heap, index)
                        } else {
                            let card = if alternating {
                                (timings.len() + index) % 2
                            } else {
                                0
                            };
                            query(heap, card)
                        };
                        timings.push(timing);
                    }
                    (start.elapsed(), timings)
                })
            })
            .collect();
        for (index, worker) in workers.into_iter().enumerate() {
            let (elapsed, timings) = worker.join().unwrap();
            let role = if index < 2 { "alloc_free" } else { "query" };
            emit(objects, mode, role, index, elapsed, &timings);
        }
    });
}

#[test]
#[ignore = "run explicitly in release mode for host timings"]
fn benchmark_client_vram() {
    println!(
        "objects,mode,role,thread,metric,count,elapsed_ns,p50_ns,p95_ns,p99_ns,max_ns,ops_per_sec"
    );
    for (per_card, slab) in [(32, 16 * MIB), (1024, MIB), (4096, MIB / 4)] {
        let owners: Vec<_> = (0..per_card)
            .map(|slot| {
                let start = 2 * u64::from(slot) * slab;
                start..start + slab
            })
            .collect();
        let mut table: Table = Table::new();
        for card in 1..=2 {
            for (slot, range) in owners.iter().enumerate() {
                table
                    .insert(video_object(card, card, slot as u32 + 1, range.clone()))
                    .unwrap();
            }
        }
        let idle = client_bytes(HEAP_BYTES, 0..HEAP_BYTES, &owners);
        let mut with_churn = owners;
        with_churn.push(CHURN_AT..CHURN_AT + CHURN_SIZE);
        let busy = client_bytes(HEAP_BYTES, 0..HEAP_BYTES, &with_churn);
        let heap = Mutex::new(Heap {
            table,
            writer_live: [false; 2],
            expected: [idle, busy],
        });

        for (mode, alternate) in [("static_same", false), ("static_alternating", true)] {
            query(&heap, 0);
            query(&heap, usize::from(alternate));
            let start = Instant::now();
            let timings: Vec<_> = (0..STATIC_READS)
                .map(|i| query(&heap, if alternate { i % 2 } else { 0 }))
                .collect();
            emit(2 * per_card, mode, "query", 0, start.elapsed(), &timings);
        }
        for (mode, readers, alternate) in [
            ("churn_no_reader", 0, false),
            ("churn_one_same", 1, false),
            ("churn_one_alternating", 1, true),
            ("churn_two_alternating", 2, true),
        ] {
            check_churn(&heap, 2 * per_card, mode, readers, alternate);
        }
    }
}
