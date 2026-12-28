//! Typed independent Rust-state encoding for the selected software clock factory.
//! No original RM heap, native C++ owner, or executable vtable is accepted.
//! Partial roles reject reads of every unencoded field rather than defaulting
//! missing GPU/MemorySystem/FUSE/display facts to their zero padding bytes.
use super::{
    clock_inputs::ObjectOwner,
    clock_level_memory::{Memory, Role},
};
use core::num::{NonZeroU32, NonZeroU64};
use nv_rs_abi::NvStatus;
const INVALID: NvStatus = NvStatus(0x40);
/// Actual links and scalar fields produced by the Rust GPU owner. The clock
/// assembler does not discover hardware facts or select a HAL variant.
pub struct Gpu {
    pub object: ObjectOwner,
    pub memory: ObjectOwner,
    pub fuse: ObjectOwner,
    pub bus: ObjectOwner,
    pub display: Option<ObjectOwner>,
    pub notification_owner_2068: u64,
    pub skip_1078_921: bool,
}
pub struct MemorySystem {
    pub object: ObjectOwner,
    pub engine_mask_method: NonZeroU64,
    pub kind_4384: u32,
}
pub struct Fuse {
    pub object: ObjectOwner,
    pub query_118_method: NonZeroU64,
}
pub struct Bus {
    pub object: ObjectOwner,
    pub count_664: u32,
}
pub struct Display {
    pub object: ObjectOwner,
    pub field_190a: bool,
}
/// Every table entry is an observed null or an independently constructed Rust
/// VBIOS-derived table owner; None must not represent unavailable parsing.
pub struct Clock {
    pub object: ObjectOwner,
    pub resource_head: NonZeroU64,
    pub tables: [Option<ObjectOwner>; 18],
    pub pll_settle_time: NonZeroU32,
    pub protected_slots_1498: u64,
    pub diagnostic_field_14a0: u64,
    pub mode_7e0: bool,
    pub field_7d3: u16,
    pub flags_1070: u32,
}
pub struct Inputs {
    pub gpu: Gpu,
    pub clock: Clock,
    pub memory: MemorySystem,
    pub fuse: Fuse,
    pub bus: Bus,
    pub display: Option<Display>,
}
fn same(owner: NonZeroU32, object: ObjectOwner) -> Result<(), NvStatus> {
    if object.gpu == owner {
        Ok(())
    } else {
        Err(INVALID)
    }
}
fn write(
    memory: &mut Memory<'_, '_>,
    object: ObjectOwner,
    offset: u64,
    width: u8,
    value: u64,
) -> Result<(), NvStatus> {
    memory.store(
        object.identity.get().checked_add(offset).ok_or(INVALID)?,
        width,
        value,
    )
}
/// Encode only the selected020153/021074 software-factory input subset. Actual
/// resource construction (017001/020551), remaining PreInit dependencies, HAL
/// selection and physical providers remain prerequisites of the owning caller.
/// This returns no GPU-ready token. Input table bytes/resources stay retained.
pub fn assemble(memory: &mut Memory<'_, '_>, inputs: &Inputs) -> Result<(), NvStatus> {
    let owner = memory.owner();
    let g = &inputs.gpu;
    let c = &inputs.clock;
    for object in [
        g.object,
        g.memory,
        g.fuse,
        g.bus,
        c.object,
        inputs.memory.object,
        inputs.fuse.object,
        inputs.bus.object,
    ] {
        same(owner, object)?;
    }
    if g.memory != inputs.memory.object
        || g.fuse != inputs.fuse.object
        || g.bus != inputs.bus.object
        || g.display != inputs.display.as_ref().map(|p| p.object)
    {
        return Err(INVALID);
    }
    for (object, size, role) in [
        (g.object, 0x2070, Role::GpuClockFacts),
        (c.object, 0x14a8, Role::ClockManagerFacts),
        (g.memory, 0x4388, Role::MemorySystemClockFacts),
        (g.fuse, 0x120, Role::FuseClockFacts),
        (g.bus, 0x668, Role::BusClockFacts),
    ] {
        memory.validate_region(object.identity.get(), size, role, true)?;
    }
    if let Some(p) = &inputs.display {
        same(owner, p.object)?;
        memory.validate_region(
            p.object.identity.get(),
            0x190b,
            Role::DisplayClockFacts,
            true,
        )?;
    }
    memory.validate_region(c.resource_head.get(), 0x18, Role::Other, false)?;
    for table in c.tables.iter().flatten() {
        same(owner, *table)?;
        memory.validate_region(table.identity.get(), 1, Role::Table, false)?;
    }
    // All owner/region checks finish before the first mutation. The numeric
    // labels identify concrete Rust implementations, never callable pointers.
    for (offset, value) in [
        (0x1ec0, g.memory.identity.get()),
        (0x1e78, g.fuse.identity.get()),
        (0x1f78, g.bus.identity.get()),
        (0x1f70, g.display.map_or(0, |p| p.identity.get())),
        (0x2068, g.notification_owner_2068),
    ] {
        write(memory, g.object, offset, 64, value)?;
    }
    write(memory, g.object, 0x921, 8, u64::from(g.skip_1078_921))?;
    for (offset, value) in [
        (0x138, 0x06346210),
        (0x140, 0x0637c590),
        (0x218, 0x06346b00),
        (0x800, c.resource_head.get()),
        (0x8a0, 0),
        (0x1498, c.protected_slots_1498),
        (0x14a0, c.diagnostic_field_14a0),
    ] {
        write(memory, c.object, offset, 64, value)?;
    }
    for (index, table) in c.tables.iter().enumerate() {
        write(
            memory,
            c.object,
            0x810 + index as u64 * 8,
            64,
            table.map_or(0, |t| t.identity.get()),
        )?;
    }
    write(
        memory,
        c.object,
        0x1300,
        32,
        u64::from(c.pll_settle_time.get()),
    )?;
    write(memory, c.object, 0x7e0, 8, u64::from(c.mode_7e0))?;
    write(memory, c.object, 0x7d3, 16, u64::from(c.field_7d3))?;
    write(memory, c.object, 0x1070, 32, u64::from(c.flags_1070))?;
    write(
        memory,
        g.memory,
        0x8c0,
        64,
        inputs.memory.engine_mask_method.get(),
    )?;
    write(
        memory,
        g.memory,
        0x4384,
        32,
        u64::from(inputs.memory.kind_4384),
    )?;
    write(
        memory,
        g.fuse,
        0x118,
        64,
        inputs.fuse.query_118_method.get(),
    )?;
    write(memory, g.bus, 0x664, 32, u64::from(inputs.bus.count_664))?;
    if let Some(p) = &inputs.display {
        write(memory, p.object, 0x190a, 8, u64::from(p.field_190a))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::clock_level_memory::Region;

    const GPU_ADDR: u64 = 0x0010_0000;
    const CLK_ADDR: u64 = 0x0020_0000;
    const MEM_ADDR: u64 = 0x0030_0000;
    const FUSE_ADDR: u64 = 0x0040_0000;
    const BUS_ADDR: u64 = 0x0050_0000;
    const DISP_ADDR: u64 = 0x0060_0000;
    const RES_ADDR: u64 = 0x0070_0000;
    const TBL0_ADDR: u64 = 0x0080_0000;
    const TBL17_ADDR: u64 = 0x0081_0000;

    fn owner(gpu: u32, addr: u64) -> ObjectOwner {
        ObjectOwner {
            gpu: NonZeroU32::new(gpu).unwrap(),
            identity: NonZeroU64::new(addr).unwrap(),
        }
    }

    fn base_inputs(gpu_id: u32, with_display: bool) -> Inputs {
        let mut tables = [None; 18];
        tables[0] = Some(owner(gpu_id, TBL0_ADDR));
        tables[17] = Some(owner(gpu_id, TBL17_ADDR));
        Inputs {
            gpu: Gpu {
                object: owner(gpu_id, GPU_ADDR),
                memory: owner(gpu_id, MEM_ADDR),
                fuse: owner(gpu_id, FUSE_ADDR),
                bus: owner(gpu_id, BUS_ADDR),
                display: with_display.then(|| owner(gpu_id, DISP_ADDR)),
                notification_owner_2068: 0x1122_3344_5566_7788,
                skip_1078_921: true,
            },
            clock: Clock {
                object: owner(gpu_id, CLK_ADDR),
                resource_head: NonZeroU64::new(RES_ADDR).unwrap(),
                tables,
                pll_settle_time: NonZeroU32::new(125).unwrap(),
                protected_slots_1498: 0xdead_beef_cafe_0001,
                diagnostic_field_14a0: 0x0102_0304_0506_0708,
                mode_7e0: true,
                field_7d3: 0x4321,
                flags_1070: 0x89ab_cdef,
            },
            memory: MemorySystem {
                object: owner(gpu_id, MEM_ADDR),
                engine_mask_method: NonZeroU64::new(0x00aa_00bb_00cc_00dd).unwrap(),
                kind_4384: 0x5a5a_1234,
            },
            fuse: Fuse {
                object: owner(gpu_id, FUSE_ADDR),
                query_118_method: NonZeroU64::new(0x00ee_00ff_0011_0022).unwrap(),
            },
            bus: Bus {
                object: owner(gpu_id, BUS_ADDR),
                count_664: 19,
            },
            display: with_display.then(|| Display {
                object: owner(gpu_id, DISP_ADDR),
                field_190a: true,
            }),
        }
    }

    #[test]
    fn assemble_encodes_all_fact_regions_with_and_without_display() {
        let gpu_owner = NonZeroU32::new(1).unwrap();
        let mut gpu_buf = [0xa5u8; 0x2070];
        let mut clk_buf = [0xa5u8; 0x14a8];
        let mut mem_buf = [0xa5u8; 0x4388];
        let mut fuse_buf = [0xa5u8; 0x120];
        let mut bus_buf = [0xa5u8; 0x668];
        let mut disp_buf = [0xa5u8; 0x190b];
        let mut res_buf = [0u8; 0x18];
        let mut tbl0_buf = [0u8; 4];
        let mut tbl17_buf = [0u8; 4];

        let mut regions = [
            Region {
                owner: gpu_owner,
                address: NonZeroU64::new(GPU_ADDR).unwrap(),
                role: Role::GpuClockFacts,
                writable: true,
                bytes: &mut gpu_buf,
            },
            Region {
                owner: gpu_owner,
                address: NonZeroU64::new(CLK_ADDR).unwrap(),
                role: Role::ClockManagerFacts,
                writable: true,
                bytes: &mut clk_buf,
            },
            Region {
                owner: gpu_owner,
                address: NonZeroU64::new(MEM_ADDR).unwrap(),
                role: Role::MemorySystemClockFacts,
                writable: true,
                bytes: &mut mem_buf,
            },
            Region {
                owner: gpu_owner,
                address: NonZeroU64::new(FUSE_ADDR).unwrap(),
                role: Role::FuseClockFacts,
                writable: true,
                bytes: &mut fuse_buf,
            },
            Region {
                owner: gpu_owner,
                address: NonZeroU64::new(BUS_ADDR).unwrap(),
                role: Role::BusClockFacts,
                writable: true,
                bytes: &mut bus_buf,
            },
            Region {
                owner: gpu_owner,
                address: NonZeroU64::new(DISP_ADDR).unwrap(),
                role: Role::DisplayClockFacts,
                writable: true,
                bytes: &mut disp_buf,
            },
            Region {
                owner: gpu_owner,
                address: NonZeroU64::new(RES_ADDR).unwrap(),
                role: Role::Other,
                writable: false,
                bytes: &mut res_buf,
            },
            Region {
                owner: gpu_owner,
                address: NonZeroU64::new(TBL0_ADDR).unwrap(),
                role: Role::Table,
                writable: false,
                bytes: &mut tbl0_buf,
            },
            Region {
                owner: gpu_owner,
                address: NonZeroU64::new(TBL17_ADDR).unwrap(),
                role: Role::Table,
                writable: false,
                bytes: &mut tbl17_buf,
            },
        ];
        let mut mem = Memory::bind(gpu_owner, &mut regions).unwrap();
        let inputs = base_inputs(1, true);
        assert_eq!(assemble(&mut mem, &inputs), Ok(()));

        // GPU facts
        assert_eq!(mem.load(GPU_ADDR + 0x1ec0, 64), Ok(MEM_ADDR));
        assert_eq!(mem.load(GPU_ADDR + 0x1e78, 64), Ok(FUSE_ADDR));
        assert_eq!(mem.load(GPU_ADDR + 0x1f78, 64), Ok(BUS_ADDR));
        assert_eq!(mem.load(GPU_ADDR + 0x1f70, 64), Ok(DISP_ADDR));
        assert_eq!(mem.load(GPU_ADDR + 0x2068, 64), Ok(0x1122_3344_5566_7788));
        assert_eq!(mem.load(GPU_ADDR + 0x921, 8), Ok(1));
        assert_eq!(mem.load(GPU_ADDR + 0x100, 32), Err(NvStatus::NOT_SUPPORTED));

        // Clock manager facts
        assert_eq!(mem.load(CLK_ADDR + 0x138, 64), Ok(0x0634_6210));
        assert_eq!(mem.load(CLK_ADDR + 0x140, 64), Ok(0x0637_c590));
        assert_eq!(mem.load(CLK_ADDR + 0x218, 64), Ok(0x0634_6b00));
        assert_eq!(mem.load(CLK_ADDR + 0x800, 64), Ok(RES_ADDR));
        assert_eq!(mem.load(CLK_ADDR + 0x8a0, 64), Ok(0));
        assert_eq!(mem.load(CLK_ADDR + 0x1498, 64), Ok(0xdead_beef_cafe_0001));
        assert_eq!(mem.load(CLK_ADDR + 0x14a0, 64), Ok(0x0102_0304_0506_0708));
        assert_eq!(mem.load(CLK_ADDR + 0x810, 64), Ok(TBL0_ADDR));
        for i in 1u64..17 {
            assert_eq!(mem.load(CLK_ADDR + 0x810 + i * 8, 64), Ok(0));
        }
        assert_eq!(mem.load(CLK_ADDR + 0x810 + 17 * 8, 64), Ok(TBL17_ADDR));
        assert_eq!(mem.load(CLK_ADDR + 0x1300, 32), Ok(125));
        assert_eq!(mem.load(CLK_ADDR + 0x7e0, 8), Ok(1));
        assert_eq!(mem.load(CLK_ADDR + 0x7d3, 16), Ok(0x4321));
        assert_eq!(mem.load(CLK_ADDR + 0x1070, 32), Ok(0x89ab_cdef));

        // MemorySystem, Fuse, Bus, Display facts
        assert_eq!(mem.load(MEM_ADDR + 0x8c0, 64), Ok(0x00aa_00bb_00cc_00dd));
        assert_eq!(mem.load(MEM_ADDR + 0x4384, 32), Ok(0x5a5a_1234));
        assert_eq!(mem.load(FUSE_ADDR + 0x118, 64), Ok(0x00ee_00ff_0011_0022));
        assert_eq!(mem.load(BUS_ADDR + 0x664, 32), Ok(19));
        assert_eq!(mem.load(DISP_ADDR + 0x190a, 8), Ok(1));

        // Re-assembling with display: None clears GPU+0x1f70 to 0.
        let inputs_no_disp = base_inputs(1, false);
        assert_eq!(assemble(&mut mem, &inputs_no_disp), Ok(()));
        assert_eq!(mem.load(GPU_ADDR + 0x1f70, 64), Ok(0));
    }

    #[test]
    fn assemble_preflight_rejections_leave_all_regions_untouched() {
        let gpu_owner = NonZeroU32::new(1).unwrap();
        let mut gpu_buf = [0x5au8; 0x2070];
        let mut clk_buf = [0x5au8; 0x14a8];
        let mut mem_buf = [0x5au8; 0x4388];
        let mut fuse_buf = [0x5au8; 0x120];
        let mut bus_buf = [0x5au8; 0x668];
        let mut disp_buf = [0x5au8; 0x190b];
        let mut res_buf = [0u8; 0x18];
        let mut tbl0_buf = [0u8; 4];

        let mut regions = [
            Region {
                owner: gpu_owner,
                address: NonZeroU64::new(GPU_ADDR).unwrap(),
                role: Role::GpuClockFacts,
                writable: true,
                bytes: &mut gpu_buf,
            },
            Region {
                owner: gpu_owner,
                address: NonZeroU64::new(CLK_ADDR).unwrap(),
                role: Role::ClockManagerFacts,
                writable: true,
                bytes: &mut clk_buf,
            },
            Region {
                owner: gpu_owner,
                address: NonZeroU64::new(MEM_ADDR).unwrap(),
                role: Role::MemorySystemClockFacts,
                writable: true,
                bytes: &mut mem_buf,
            },
            Region {
                owner: gpu_owner,
                address: NonZeroU64::new(FUSE_ADDR).unwrap(),
                role: Role::FuseClockFacts,
                writable: true,
                bytes: &mut fuse_buf,
            },
            Region {
                owner: gpu_owner,
                address: NonZeroU64::new(BUS_ADDR).unwrap(),
                role: Role::BusClockFacts,
                writable: true,
                bytes: &mut bus_buf,
            },
            Region {
                owner: gpu_owner,
                address: NonZeroU64::new(DISP_ADDR).unwrap(),
                role: Role::DisplayClockFacts,
                writable: true,
                bytes: &mut disp_buf,
            },
            Region {
                owner: gpu_owner,
                address: NonZeroU64::new(RES_ADDR).unwrap(),
                role: Role::Other,
                writable: false,
                bytes: &mut res_buf,
            },
            Region {
                owner: gpu_owner,
                address: NonZeroU64::new(TBL0_ADDR).unwrap(),
                role: Role::Table,
                writable: false,
                bytes: &mut tbl0_buf,
            },
        ];

        // 1. Foreign GPU owner in object or table
        let mut foreign = base_inputs(1, false);
        foreign.clock.tables[17] = None;
        foreign.gpu.object = owner(2, GPU_ADDR);
        {
            let mut mem = Memory::bind(gpu_owner, &mut regions).unwrap();
            assert_eq!(assemble(&mut mem, &foreign), Err(INVALID));
        }

        // 2. Mismatched link vs concrete struct (display present on gpu, None on inputs)
        let mut mismatch = base_inputs(1, false);
        mismatch.clock.tables[17] = None;
        mismatch.gpu.display = Some(owner(1, DISP_ADDR));
        {
            let mut mem = Memory::bind(gpu_owner, &mut regions).unwrap();
            assert_eq!(assemble(&mut mem, &mismatch), Err(INVALID));
        }

        // 3. Read-only bus region fails validate_region with INVALID
        regions[4].writable = false;
        let mut ro_bus = base_inputs(1, false);
        ro_bus.clock.tables[17] = None;
        {
            let mut mem = Memory::bind(gpu_owner, &mut regions).unwrap();
            assert_eq!(assemble(&mut mem, &ro_bus), Err(INVALID));
        }

        // 4. Missing table region (tbl17 not bound) fails with NOT_SUPPORTED
        regions[4].writable = true;
        let missing_tbl = base_inputs(1, true);
        {
            let mut mem = Memory::bind(gpu_owner, &mut regions).unwrap();
            assert_eq!(
                assemble(&mut mem, &missing_tbl),
                Err(NvStatus::NOT_SUPPORTED)
            );
        }

        // Every writable facts buffer must still hold its untouched 0x5a sentinel.
        assert!(gpu_buf.iter().all(|&b| b == 0x5a));
        assert!(clk_buf.iter().all(|&b| b == 0x5a));
        assert!(mem_buf.iter().all(|&b| b == 0x5a));
        assert!(fuse_buf.iter().all(|&b| b == 0x5a));
        assert!(bus_buf.iter().all(|&b| b == 0x5a));
        assert!(disp_buf.iter().all(|&b| b == 0x5a));
    }
}
