//! Compares the partition mode code with the executed original (`tools/generate_tpc_partition_oracle.py`).
use super::*;
extern crate std;
use std::vec::Vec;

const VECTORS: &str = include_str!("tpc_partition_vectors.txt");
const STOP_FAILS: u32 = 1001;
const RESUME_FAILS: u32 = 1002;
const ALLOC_FAILS: u32 = 1003;

struct Group {
    loaded: bool,
    legacy: bool,
    tpcs: usize,
    max_subcontexts: u32,
    fail: u32,
    patches: u32,
    ops: Vec<u32>,
}

impl Group {
    fn step(&mut self, op: [u32; 3], fails: bool, status: u32) -> Result<(), NvStatus> {
        self.ops.extend(op);
        if fails {
            Err(NvStatus(status))
        } else {
            Ok(())
        }
    }
}

impl Io for Group {
    fn loaded(&self) -> bool {
        self.loaded
    }
    fn legacy(&self) -> bool {
        self.legacy
    }
    fn tpcs(&self) -> usize {
        self.tpcs
    }
    fn max_subcontexts(&self) -> u32 {
        self.max_subcontexts
    }
    fn stop(&mut self) -> Result<(), NvStatus> {
        self.step([1, 0, 0], self.fail == STOP_FAILS, 0x65)
    }
    fn resume(&mut self) -> Result<(), NvStatus> {
        self.step([2, 0, 0], self.fail == RESUME_FAILS, 0x62)
    }
    fn patch(&mut self, register: u32, value: u32) -> Result<(), NvStatus> {
        self.patches += 1;
        self.step([3, register, value], self.fail == self.patches, 0x1a)
    }
    fn reserve_table(&mut self) -> bool {
        self.fail != ALLOC_FAILS
    }
}

fn digest(words: &[u32]) -> u64 {
    let bytes = words.iter().flat_map(|word| word.to_le_bytes());
    bytes.fold(0xcbf2_9ce4_8422_2325, |value, byte| {
        (value ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
    })
}

fn number(text: &str) -> u32 {
    text.parse().expect("a number")
}

fn table(kind: &str, tpcs: usize) -> Option<Table> {
    match kind {
        "none" => None,
        "full" => Some(Table::full(tpcs)),
        "odd" => Some(Table {
            enabled: 0xaaaa_aaaa_aaaa_aaaa & ((1 << tpcs) - 1),
            sm_ids: core::array::from_fn(|tpc| 3 * tpc as u16 + 0x101),
        }),
        _ => panic!("table {kind}"),
    }
}

fn subcontext(text: &str, tpcs: usize) -> Subcontext {
    let mut fields = text.split(':');
    let mut next = || fields.next().expect("id:dirty:table");
    Subcontext {
        id: number(next()),
        dirty: next() == "1",
        table: table(next(), tpcs),
    }
}

fn request(argument: &str) -> Option<Vec<Entry>> {
    let (count, entries) = argument.split_once(',').unwrap_or((argument, ""));
    if count == "-" {
        return None;
    }
    let mut entries: Vec<_> = entries
        .split_terminator(',')
        .map(|entry| {
            let (tpc, sm_id) = entry.split_once(':').expect("tpc:id");
            Entry {
                tpc: number(tpc) as u16,
                sm_id: number(sm_id) as u16,
            }
        })
        .collect();
    // The original refuses these counts before it reads an entry.
    entries.resize(number(count) as usize, Entry { tpc: 0, sm_id: 0 });
    Some(entries)
}

fn table_words(subcontexts: &[Subcontext], tpcs: usize) -> Vec<u32> {
    let mut words = Vec::new();
    for subcontext in subcontexts {
        words.extend([
            subcontext.id,
            u32::from(subcontext.dirty),
            u32::from(subcontext.table.is_some()),
        ]);
        let Some(table) = subcontext.table else {
            continue;
        };
        for tpc in 0..tpcs {
            let on = table.is_on(tpc);
            let sm_id = if on { u32::from(table.sm_ids[tpc]) } else { 0 };
            words.extend([u32::from(on), sm_id]);
        }
    }
    words
}

#[test]
fn every_vector_of_the_original_gives_the_same_state_and_writes() {
    let mut cases = [0; 2];
    for line in VECTORS.lines().filter(|line| !line.starts_with('#')) {
        let fields: Vec<_> = line.split_whitespace().collect();
        let [op, current, pending, all, loaded, legacy, tpcs, max, shares, fail, argument, "=", expected @ ..] =
            fields.as_slice()
        else {
            panic!("bad vector {line}");
        };
        let tpcs = number(tpcs) as usize;
        let mut group = Group {
            loaded: *loaded == "1",
            legacy: *legacy == "1",
            tpcs,
            max_subcontexts: number(max),
            fail: number(fail),
            patches: 0,
            ops: Vec::new(),
        };
        let mut partition = Partition {
            current: number(current),
            pending: number(pending),
            all_tpcs: *all == "1",
        };
        let shares = shares.split(',').filter(|share| *share != "-");
        let mut shares: Vec<_> = shares.map(|share| subcontext(share, tpcs)).collect();
        let status = if *op == "mode" {
            cases[0] += 1;
            let (mode, all) = argument.split_once(':').expect("mode:all");
            set_mode(
                &mut group,
                &mut partition,
                &mut shares,
                number(mode),
                all == "1",
            )
        } else {
            cases[1] += 1;
            let request = request(argument);
            set_table(&mut group, &partition, &mut shares[0], request.as_deref())
        };
        let result = std::format!(
            "{:#x} {} {} {} {} {:016x} {:016x}",
            status.0,
            partition.current,
            partition.pending,
            u8::from(partition.all_tpcs),
            group.ops.len() / 3,
            digest(&group.ops),
            digest(&table_words(&shares, tpcs)),
        );
        assert_eq!(result, expected.join(" "), "{line}");
    }
    assert!(cases[0] > 300 && cases[1] > 300, "{cases:?}");
}

/// The request of the MPS server: before the group has channels, and then at the load of the context.
#[test]
fn the_dynamic_mode_waits_for_the_context_and_then_enables_all_tpcs() {
    let mut group = Group {
        loaded: false,
        legacy: false,
        tpcs: 40,
        max_subcontexts: 64,
        fail: 0,
        patches: 0,
        ops: Vec::new(),
    };
    let mut partition = Partition::default();
    let status = set_mode(&mut group, &mut partition, &mut [], MODE_DYNAMIC, true);
    assert_eq!((status, group.ops.len()), (status::OK, 0));
    assert_eq!(
        (partition.current, partition.pending),
        (MODE_NONE, MODE_DYNAMIC)
    );

    group.loaded = true;
    let (mode, all) = (partition.pending, partition.all_tpcs);
    let status = set_mode(&mut group, &mut partition, &mut [], mode, all);
    assert_eq!((status, partition.current), (status::OK, MODE_DYNAMIC));
    let mut expected = std::vec![[1, 0, 0]];
    for id in 0..64 {
        expected.push([3, 0x40_5b2c, id << 16 | 4]);
        expected.push([3, 0x40_5b30, 0xffff_ffff]);
        expected.push([3, 0x40_5b30, 0xff]);
    }
    expected.extend([[3, 0x40_5b2c, 2], [2, 0, 0]]);
    assert_eq!(group.ops, expected.concat());
}
