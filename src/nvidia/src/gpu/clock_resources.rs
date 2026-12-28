//! Original017001 resource allocation and append, for independently owned Rust
//! storage. Logical addresses identify retained allocations, never native RM
//! objects. Allocation failures are original null returns; unavailable services
//! and invalid ownership remain outer errors with partial allocations retained.
use core::num::NonZeroU64;
use nv_rs_abi::NvStatus;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Backend(NvStatus),
    WalkBudget,
}
/// Every successful allocation must remain owned, even when a later operation
/// fails before the resource can be linked. The owner must quarantine partial
/// construction until it can recover or destroy all retained allocations.
pub trait Io {
    fn allocate(&mut self, bytes: u32) -> Result<Option<NonZeroU64>, NvStatus>;
    fn zero(&mut self, address: NonZeroU64, bytes: u32) -> Result<(), NvStatus>;
    fn free(&mut self, address: NonZeroU64) -> Result<(), NvStatus>;
    fn load(&mut self, address: u64, width: u8) -> Result<u64, NvStatus>;
    fn store(&mut self, address: u64, width: u8, value: u64) -> Result<(), NvStatus>;
    fn allocation_failure_notice(&mut self, site: u32) -> Result<(), NvStatus>;
}
/// Exact017001 call order, including captured initial head and payload pointer
/// store before checking its null result. A budget stops malformed Rust input
/// lists; it does not manufacture an original allocation failure/status.
pub fn allocate<B: Io>(
    io: &mut B,
    head_address: NonZeroU64,
    kind: u32,
    bytes: u32,
    walk_budget: core::num::NonZeroU32,
) -> Result<Option<NonZeroU64>, Failure> {
    let backend = Failure::Backend;
    let mut tail = io.load(head_address.get(), 64).map_err(backend)?;
    let Some(node) = io.allocate(0x18).map_err(backend)? else {
        io.allocation_failure_notice(0x55).map_err(backend)?;
        return Ok(None);
    };
    io.zero(node, 0x18).map_err(backend)?;
    let payload = io.allocate(bytes).map_err(backend)?;
    io.store(
        node.get().checked_add(8).ok_or(backend(NvStatus(0x40)))?,
        64,
        payload.map_or(0, NonZeroU64::get),
    )
    .map_err(backend)?;
    let Some(payload) = payload else {
        io.free(node).map_err(backend)?;
        io.allocation_failure_notice(0x60).map_err(backend)?;
        return Ok(None);
    };
    io.zero(payload, bytes).map_err(backend)?;
    io.store(node.get(), 32, u64::from(kind)).map_err(backend)?;
    for _ in 0..walk_budget.get() {
        if tail == 0 {
            io.store(head_address.get(), 64, node.get())
                .map_err(backend)?;
            return Ok(Some(payload));
        }
        let next = io
            .load(tail.checked_add(0x10).ok_or(backend(NvStatus(0x40)))?, 64)
            .map_err(backend)?;
        if next == 0 {
            io.store(tail + 0x10, 64, node.get()).map_err(backend)?;
            return Ok(Some(payload));
        }
        tail = next;
    }
    Err(Failure::WalkBudget)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use core::num::NonZeroU32;
    use std::collections::BTreeMap;
    use std::vec::Vec;

    #[derive(Debug, PartialEq, Eq)]
    enum Op {
        Allocate(u32, Option<u64>),
        Zero(u64, u32),
        Free(u64),
        Load(u64, u8, u64),
        Store(u64, u8, u64),
        Notice(u32),
    }

    struct MockIo {
        mem: BTreeMap<u64, u64>,
        alloc_plan: Vec<Result<Option<NonZeroU64>, NvStatus>>,
        alloc_index: usize,
        ops: Vec<Op>,
        fail_load: Option<NvStatus>,
    }

    impl MockIo {
        fn new(alloc_plan: Vec<Result<Option<NonZeroU64>, NvStatus>>) -> Self {
            Self {
                mem: BTreeMap::new(),
                alloc_plan,
                alloc_index: 0,
                ops: Vec::new(),
                fail_load: None,
            }
        }
    }

    impl Io for MockIo {
        fn allocate(&mut self, bytes: u32) -> Result<Option<NonZeroU64>, NvStatus> {
            let res = self.alloc_plan[self.alloc_index];
            self.alloc_index += 1;
            if let Ok(opt) = res {
                self.ops.push(Op::Allocate(bytes, opt.map(NonZeroU64::get)));
            }
            res
        }

        fn zero(&mut self, address: NonZeroU64, bytes: u32) -> Result<(), NvStatus> {
            self.ops.push(Op::Zero(address.get(), bytes));
            Ok(())
        }

        fn free(&mut self, address: NonZeroU64) -> Result<(), NvStatus> {
            self.ops.push(Op::Free(address.get()));
            Ok(())
        }

        fn load(&mut self, address: u64, width: u8) -> Result<u64, NvStatus> {
            if let Some(err) = self.fail_load {
                return Err(err);
            }
            let val = self.mem.get(&address).copied().unwrap_or(0);
            self.ops.push(Op::Load(address, width, val));
            Ok(val)
        }

        fn store(&mut self, address: u64, width: u8, value: u64) -> Result<(), NvStatus> {
            self.mem.insert(address, value);
            self.ops.push(Op::Store(address, width, value));
            Ok(())
        }

        fn allocation_failure_notice(&mut self, site: u32) -> Result<(), NvStatus> {
            self.ops.push(Op::Notice(site));
            Ok(())
        }
    }

    #[test]
    fn allocate_into_empty_list_preserves_exact_call_order() {
        let head = NonZeroU64::new(0x1000).unwrap();
        let node = NonZeroU64::new(0x2000).unwrap();
        let payload = NonZeroU64::new(0x3000).unwrap();
        let mut io = MockIo::new(std::vec![Ok(Some(node)), Ok(Some(payload))]);

        let out = allocate(&mut io, head, 0x12, 0x80, NonZeroU32::new(4).unwrap());
        assert_eq!(out, Ok(Some(payload)));
        assert_eq!(
            io.ops,
            std::vec![
                Op::Load(0x1000, 64, 0),
                Op::Allocate(0x18, Some(0x2000)),
                Op::Zero(0x2000, 0x18),
                Op::Allocate(0x80, Some(0x3000)),
                Op::Store(0x2008, 64, 0x3000),
                Op::Zero(0x3000, 0x80),
                Op::Store(0x2000, 32, 0x12),
                Op::Store(0x1000, 64, 0x2000),
            ]
        );
    }

    #[test]
    fn allocate_appends_to_tail_and_enforces_walk_budget() {
        let head = NonZeroU64::new(0x1000).unwrap();
        let n1 = 0x2000u64;
        let n2 = 0x2100u64;
        let n3 = NonZeroU64::new(0x2200).unwrap();
        let payload = NonZeroU64::new(0x3200).unwrap();
        let mut io = MockIo::new(std::vec![Ok(Some(n3)), Ok(Some(payload))]);
        io.mem.insert(head.get(), n1);
        io.mem.insert(n1 + 0x10, n2);
        io.mem.insert(n2 + 0x10, 0);

        assert_eq!(
            allocate(&mut io, head, 7, 0x40, NonZeroU32::new(3).unwrap()),
            Ok(Some(payload))
        );
        assert_eq!(io.mem.get(&head.get()), Some(&n1));
        assert_eq!(io.mem.get(&(n2 + 0x10)), Some(&n3.get()));

        // A cyclic list stops cleanly at WalkBudget.
        let n4 = NonZeroU64::new(0x2400).unwrap();
        let p4 = NonZeroU64::new(0x3400).unwrap();
        let mut cyclic = MockIo::new(std::vec![Ok(Some(n4)), Ok(Some(p4))]);
        cyclic.mem.insert(head.get(), n1);
        cyclic.mem.insert(n1 + 0x10, n1);
        assert_eq!(
            allocate(&mut cyclic, head, 7, 0x40, NonZeroU32::new(2).unwrap()),
            Err(Failure::WalkBudget)
        );
    }

    #[test]
    fn allocation_none_paths_follow_original_order_and_notices() {
        let head = NonZeroU64::new(0x1000).unwrap();

        // Node allocation returns None -> notice 0x55, no free.
        let mut io_node = MockIo::new(std::vec![Ok(None)]);
        assert_eq!(
            allocate(&mut io_node, head, 1, 0x20, NonZeroU32::new(1).unwrap()),
            Ok(None)
        );
        assert_eq!(
            io_node.ops,
            std::vec![
                Op::Load(0x1000, 64, 0),
                Op::Allocate(0x18, None),
                Op::Notice(0x55),
            ]
        );

        // Payload allocation returns None -> store 0 at node+8, free(node), notice 0x60.
        let node = NonZeroU64::new(0x2000).unwrap();
        let mut io_payload = MockIo::new(std::vec![Ok(Some(node)), Ok(None)]);
        assert_eq!(
            allocate(&mut io_payload, head, 1, 0x20, NonZeroU32::new(1).unwrap()),
            Ok(None)
        );
        assert_eq!(
            io_payload.ops,
            std::vec![
                Op::Load(0x1000, 64, 0),
                Op::Allocate(0x18, Some(0x2000)),
                Op::Zero(0x2000, 0x18),
                Op::Allocate(0x20, None),
                Op::Store(0x2008, 64, 0),
                Op::Free(0x2000),
                Op::Notice(0x60),
            ]
        );
    }

    #[test]
    fn overflow_and_backend_errors_return_failure_backend() {
        let head = NonZeroU64::new(0x1000).unwrap();

        // Initial load error propagates directly.
        let mut io_err = MockIo::new(std::vec![]);
        io_err.fail_load = Some(NvStatus(0x11));
        assert_eq!(
            allocate(&mut io_err, head, 1, 0x20, NonZeroU32::new(1).unwrap()),
            Err(Failure::Backend(NvStatus(0x11)))
        );

        // node + 8 overflow maps to Backend(0x40).
        let hi_node = NonZeroU64::new(u64::MAX - 4).unwrap();
        let payload = NonZeroU64::new(0x3000).unwrap();
        let mut io_node_ovf = MockIo::new(std::vec![Ok(Some(hi_node)), Ok(Some(payload))]);
        assert_eq!(
            allocate(&mut io_node_ovf, head, 1, 0x20, NonZeroU32::new(1).unwrap()),
            Err(Failure::Backend(NvStatus(0x40)))
        );

        // tail + 0x10 overflow maps to Backend(0x40).
        let node = NonZeroU64::new(0x2000).unwrap();
        let mut io_tail_ovf = MockIo::new(std::vec![Ok(Some(node)), Ok(Some(payload))]);
        io_tail_ovf.mem.insert(head.get(), u64::MAX - 8);
        assert_eq!(
            allocate(&mut io_tail_ovf, head, 1, 0x20, NonZeroU32::new(2).unwrap()),
            Err(Failure::Backend(NvStatus(0x40)))
        );
    }
}
