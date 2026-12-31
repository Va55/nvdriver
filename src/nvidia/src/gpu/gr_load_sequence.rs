//! The GV100 Graphics StateLoad body: `_nv033298rm` as `_nv033664rm` calls it
//! (last argument 1), with the GV100 function-table bodies it reaches, and the
//! composition `_nv033665rm` -> `_nv033664rm` over `gr_load`.
//!
//! Compared with the original instructions by
//! `tools/check_gpu_graphics_load_binary.py`; the same tool shows that the
//! original, run on state its own constructors and InitLocked produce,
//! reproduces lines 156720-158348 of the physical V100 transcript.
//!
//! What is not here is refused, never approximated. Inputs that select an
//! original branch this module does not reproduce are rejected before the
//! first register access (`Error::Unsupported`); the two that can only be
//! seen during the sequence (a non-empty VBIOS override table, an LPWR
//! feature that takes the PMU path of `_nv033722rm`) end it with the same
//! error after earlier writes, and the caller must treat Graphics as not
//! loaded. Every cross-object function is a method of [`Io`].
use super::gr_load;
use nv_rs_abi::NvStatus;

const GPC_BROADCAST: u32 = 0x418000;
const TPC_BROADCAST: u32 = 0x419800;
const PPC_BROADCAST: u32 = 0x41be00;
const ENABLE: u32 = 0xc000_0000;
/// The register-unit tables `_nv031723rm` builds for a GV100 hold at most this
/// many units per GPC; `_nv032754rm` refuses a larger index.
pub const MAX_TPC_PER_GPC: u32 = 8;
pub const TIMEOUT: NvStatus = NvStatus(0x65);
pub const NOT_SUPPORTED: NvStatus = NvStatus(0x56);
pub const GENERIC: NvStatus = NvStatus(0xffff);
pub const INVALID_STATE: NvStatus = NvStatus(0x40);

fn gpc(index: u32) -> u32 {
    0x500000 + 0x8000 * index
}
fn tpc(gpc_index: u32, index: u32) -> u32 {
    gpc(gpc_index) + 0x4000 + 0x800 * index
}
fn ppc(gpc_index: u32, index: u32) -> u32 {
    gpc(gpc_index) + 0x3000 + 0x200 * index
}

/// One record of the array at GRinfo+570 (stride 0x1f0), filled by
/// `_nv033193rm` in InitLocked from register GPC+2608 and the fuse masks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gpc {
    /// +0: bits 4:0 of GPC+2608 (`_nv033002rm`).
    pub tpc_count: u32,
    /// +4: bits 20:16 of GPC+2608 (`_nv033003rm`).
    pub word_4: u32,
    /// +8: PPC count (`_nv032998rm`).
    pub ppc_count: u32,
    /// +1c: TPC count the GV100 function at Graphics+cd0 reports (`_nv032997rm`).
    pub graphics_tpc_count: u32,
}

/// One of the two KernelGmmu buffers (+410 first, +408 second) as the original
/// descriptor functions describe it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Buffer {
    /// `_nv043721rm(descriptor, 1, 0)`.
    pub address: u64,
    /// `_nv040815rm(OBJGMMU, descriptor)`.
    pub target: u8,
    /// `_nv043734rm(descriptor)`.
    pub flag: u32,
    /// Descriptor +30.
    pub size: u64,
}

/// State the load reads. Each field names its original location; the producer
/// is the Graphics constructor `_nv031719rm`, the class initializers
/// `_nv005687rm`/`_nv005782rm`/`_nv005783rm`, or InitLocked `_nv033662rm` with
/// `_nv033193rm` and `_nv033212rm`, unless stated.
#[derive(Clone, Copy, Debug)]
pub struct Inputs<'a> {
    /// GPU+911.
    pub gpu_911: bool,
    /// GPU+52fc: skips the buffer address writes.
    pub gpu_52fc: bool,
    /// GPU+915, +917, +918, +919, +926: read by the idle wait after a yield.
    pub gpu_915: bool,
    pub gpu_917: bool,
    pub gpu_918: bool,
    pub gpu_919: bool,
    pub gpu_926: bool,
    /// Graphics+160c, the first class-enable byte ("3D").
    pub three_d: bool,
    /// Graphics+15a2, set at the end of `_nv033662rm`.
    pub gr_15a2: bool,
    /// Graphics+50: set when `_nv033662rm` returned 0x1e; the idle wait is skipped.
    pub gr_50: bool,
    /// Dword at +38 of the base object at Graphics+100; its constructor
    /// `_nv037808rm` stores 0xffffffff.
    pub base_38: u32,
    /// Graphics+188c.
    pub gr_188c: u32,
    /// GRinfo+528, +544, +548, +554, +55c.
    pub grinfo_528: u32,
    pub grinfo_544: u32,
    pub grinfo_548: u32,
    pub grinfo_554: u32,
    pub grinfo_55c: u32,
    /// GRinfo+570 records; the count is what Graphics+c78 returns.
    pub gpcs: &'a [Gpc],
    /// The bytes at GRinfo+538 (`_nv033212rm`), at least `grinfo_554` of them.
    pub tile_map: &'a [u8],
    /// `(GPU+420(0x14) * GPU+420(0x17) + 7) >> 3`: tile-map words written.
    pub tile_words: u32,
    pub buffers: [Buffer; 2],
    /// GraphicsManager+28b..+294.
    pub grmgr_28b: [u8; 10],
    /// GPU+1ea0 (OBJMC) and GPU+22c8 (Lpwr) exist; Lpwr+272 and Lpwr+11c0.
    pub mc_present: bool,
    pub lpwr_present: bool,
    pub lpwr_272: bool,
    pub lpwr_11c0_present: bool,
    /// The sw_non_ctx_load list (netlist region 6): 8-byte (address, data) pairs.
    pub non_ctx_load: &'a [u8],
    /// Selectors of original branches this module refuses.
    pub refused: Refused,
}

/// The fields `_nv033729rm` reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Idle {
    pub gr_50: bool,
    pub gpu_915: bool,
    pub gpu_917: bool,
    pub gpu_918: bool,
    pub gpu_919: bool,
    pub gpu_926: bool,
}

/// The fields `_nv033722rm` reads before its LPWR query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lpwr {
    pub mc_present: bool,
    pub lpwr_present: bool,
    pub lpwr_272: bool,
    pub lpwr_11c0_present: bool,
}

impl Inputs<'_> {
    pub fn idle(&self) -> Idle {
        Idle {
            gr_50: self.gr_50,
            gpu_915: self.gpu_915,
            gpu_917: self.gpu_917,
            gpu_918: self.gpu_918,
            gpu_919: self.gpu_919,
            gpu_926: self.gpu_926,
        }
    }
    pub fn lpwr(&self) -> Lpwr {
        Lpwr {
            mc_present: self.mc_present,
            lpwr_present: self.lpwr_present,
            lpwr_272: self.lpwr_272,
            lpwr_11c0_present: self.lpwr_11c0_present,
        }
    }
}

/// Each `true` field makes [`run`] return `Error::Unsupported` before any access.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Refused {
    /// GPU+90e (changes the count Graphics+ef8 returns and the timeouts).
    pub gpu_90e: bool,
    /// GPU+e00 (KernelGraphics+180 and +198 take their assertion paths).
    pub gpu_e00: bool,
    /// GPU+d2c == 10 and GPU+d30 == 1 on the platforms `_nv054322rm` or
    /// `_nv054323rm` accept: extra GPC+8a4/+8a8 writes in `_nv033207rm`.
    pub gpu_d2c_path: bool,
    /// GPU+22e8 object present and its `_nv051499rm` acting: the routine
    /// returns at once unless the object's byte +21c0 is set and +2c8 clear
    /// (`gr_level::pmgr_051499_acts`).
    pub gpu_22e8_present: bool,
    /// `_nv041838rm` true (MIG in use): instance selection and `_nv045161rm`.
    pub mig_in_use: bool,
    /// Byte +1f8 of the Graphics+15e8 object: FECS already runs, `_nv033633rm`.
    pub fecs_running: bool,
    /// Graphics+15c9 clear: the fourth feature step writes and verifies
    /// through Graphics+7f0 and +798. The GV100 initializer sets the byte.
    pub gr_15c9_clear: bool,
    /// Graphics+15ca, +15e5, +18d4 set.
    pub gr_15ca: bool,
    pub gr_15e5: bool,
    pub gr_18d4: bool,
    /// A multi-GPU broadcast is active (`_nv031390rm` or GPU+cac != 0x20).
    pub multi_gpu: bool,
}

/// Bytes the load stores in the GraphicsManager record (+2b0) per feature
/// step: wanted (hardware word or override), done, allowed (property).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Feature {
    pub wanted: bool,
    pub done: bool,
    pub allowed: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Outputs {
    /// Record +20.., +110.., +e8.., +138.., +160...
    pub features: [Feature; 5],
    /// KernelGraphics+1a9.
    pub kgr_1a9: bool,
    /// GRinfo+608 when a GPC exists.
    pub grinfo_608: u32,
    /// GRinfo+614.
    pub grinfo_614: u8,
}

/// Version and entry count of the table `_nv000194rm` returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Overrides {
    pub version: u32,
    pub count: u32,
}

/// Register access, time and the functions of other objects. An `Err` of the
/// outer `Result` means the provider cannot perform the call; an inner value
/// is what the original function returned.
pub trait Io {
    type Unavailable;
    fn read(&mut self, offset: u32) -> Result<u32, Self::Unavailable>;
    fn write(&mut self, offset: u32, value: u32) -> Result<(), Self::Unavailable>;
    /// `_nv059509rm(GPU+1e08, &timeout, 0, 0)`.
    fn timeout_start(&mut self) -> Result<(), Self::Unavailable>;
    /// `_nv059505rm(GPU+1e08, &timeout, line)` on the most recent start.
    fn timeout_check(&mut self, line: u32) -> Result<NvStatus, Self::Unavailable>;
    /// `_nv049819rm()`.
    fn yield_now(&mut self) -> Result<(), Self::Unavailable>;
    /// `_nv027871rm(gpu, OBJFIFO, 0xd334df00 | instance, 0, &busy, 0)`: the
    /// engine status query. `Ok(busy)` when it returned 0.
    fn engine_busy(&mut self) -> Result<Result<bool, NvStatus>, Self::Unavailable>;
    /// `_nv033180rm(gpu, graphics, 0)` after each timeout check of the idle wait.
    fn idle_wait_trace(&mut self) -> Result<(), Self::Unavailable>;
    /// `_nv032687rm(gpu, graphics)` when the idle wait times out.
    fn idle_timeout_dump(&mut self) -> Result<(), Self::Unavailable>;
    /// `_nv000194rm(gpu, &table)`.
    fn vbios_overrides(&mut self) -> Result<Result<Overrides, NvStatus>, Self::Unavailable>;
    /// The function at MemorySystem+fa8 (`_nv045299rm`) with Graphics+1593 set
    /// around it: the ZBC tables. Its return value is not used.
    fn zbc_tables(&mut self, argument: u32) -> Result<(), Self::Unavailable>;
    /// `_nv042917rm(gpu, Lpwr+11c0, 0, 2)`.
    fn lpwr_feature_supported(&mut self) -> Result<bool, Self::Unavailable>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error<E> {
    /// The inputs or a service answer select an original branch this module
    /// does not reproduce. The text names it.
    Unsupported(&'static str),
    Unavailable(E),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Completion {
    /// What `_nv033298rm` returns.
    pub status: NvStatus,
    pub outputs: Outputs,
}

/// The reason [`run`] and [`load`] would refuse these inputs before any
/// access, if there is one.
pub fn refusal(inputs: &Inputs<'_>) -> Option<&'static str> {
    let refused = &inputs.refused;
    let checks = [
        (refused.gpu_90e, "GPU+90e"),
        (refused.gpu_e00, "GPU+e00"),
        (refused.gpu_d2c_path, "GPU+d2c platform path"),
        (refused.gpu_22e8_present, "GPU+22e8 object"),
        (refused.mig_in_use, "MIG in use"),
        (refused.fecs_running, "FECS already running"),
        (refused.gr_15c9_clear, "Graphics+15c9 clear"),
        (refused.gr_15ca, "Graphics+15ca"),
        (refused.gr_15e5, "Graphics+15e5"),
        (refused.gr_18d4, "Graphics+18d4"),
        (refused.multi_gpu, "multi-GPU broadcast"),
        (inputs.gpcs.is_empty(), "no GPC"),
        (inputs.gpcs.len() > 32, "GPC count"),
        (
            inputs.grinfo_548 as usize > inputs.gpcs.len(),
            "GRinfo+548 above the GPC count",
        ),
        (
            (inputs.tile_map.len() as u64) < u64::from(inputs.grinfo_554),
            "tile map shorter than GRinfo+554",
        ),
        (inputs.grinfo_554 > 96, "GRinfo+554 above the divisor table"),
        (
            !inputs.non_ctx_load.len().is_multiple_of(8),
            "non-ctx list length",
        ),
        (
            inputs.gpcs.iter().any(|gpc| {
                gpc.tpc_count > MAX_TPC_PER_GPC
                    || gpc.ppc_count > 3
                    || gpc.graphics_tpc_count > MAX_TPC_PER_GPC
            }),
            "unit index above the register-unit tables",
        ),
    ];
    checks
        .iter()
        .find(|(refuse, _)| *refuse)
        .map(|(_, text)| *text)
}

/// `_nv033729rm(gpu, graphics, 1, &timeout)` (grWaitIdle_GM107) on the most
/// recently started timeout.
pub fn wait_idle<I: Io>(io: &mut I, inputs: &Idle) -> Result<NvStatus, Error<I::Unavailable>> {
    if inputs.gr_50 {
        return Ok(NvStatus::OK);
    }
    let mut busy = false;
    let mut check = NvStatus::OK;
    loop {
        io.read(0x400700).map_err(Error::Unavailable)?;
        // A failed query is logged and leaves the earlier answer in place.
        if let Ok(answer) = io.engine_busy().map_err(Error::Unavailable)? {
            busy = answer;
        }
        let current = io.read(0x409b00).map_err(Error::Unavailable)?;
        // Graphics+d10 _nv033245rm: PMC enable bit 12.
        let enabled = io.read(0x200).map_err(Error::Unavailable)? >> 12 & 1 != 0;
        if current & 0x8000_0000 == 0 || !enabled {
            return Ok(NvStatus::OK);
        }
        let pending = io.read(0x40060c).map_err(Error::Unavailable)?;
        if pending & 1 == 0 && !busy {
            return Ok(NvStatus::OK);
        }
        io.yield_now().map_err(Error::Unavailable)?;
        if check == TIMEOUT {
            io.idle_timeout_dump().map_err(Error::Unavailable)?;
            return Ok(TIMEOUT);
        }
        if inputs.gpu_917 || inputs.gpu_918 || inputs.gpu_919 || inputs.gpu_926 || !inputs.gpu_915 {
            return Ok(NvStatus::OK);
        }
        check = io.timeout_check(0xb3f).map_err(Error::Unavailable)?;
        io.idle_wait_trace().map_err(Error::Unavailable)?;
    }
}

/// `_nv033722rm(gpu, graphics, argument)` up to and including its LPWR query.
///
/// `gr_1593` is Graphics+1593, which `_nv033298rm` sets around the
/// MemorySystem ZBC service: with it set the routine returns 0 after the
/// query whatever the answer. With it clear a supported feature leads to the
/// register-sequence and PMU exchange of the routine, which is not reproduced
/// and ends the caller with `Error::Unsupported`.
pub fn lpwr_033722<I: Io>(
    io: &mut I,
    inputs: &Lpwr,
    gr_1593: bool,
) -> Result<NvStatus, Error<I::Unavailable>> {
    if !inputs.mc_present {
        return Ok(NOT_SUPPORTED);
    }
    if !inputs.lpwr_present || !inputs.lpwr_272 || !inputs.lpwr_11c0_present {
        return Ok(NvStatus::OK);
    }
    if io.lpwr_feature_supported().map_err(Error::Unavailable)? && !gr_1593 {
        return Err(Error::Unsupported("LPWR path of _nv033722rm"));
    }
    Ok(NvStatus::OK)
}

struct Run<'a, 'b, I: Io> {
    io: &'b mut I,
    inputs: &'b Inputs<'a>,
    outputs: Outputs,
}

type Step<T, I> = Result<T, Error<<I as Io>::Unavailable>>;

impl<I: Io> Run<'_, '_, I> {
    fn read(&mut self, offset: u32) -> Step<u32, I> {
        self.io.read(offset).map_err(Error::Unavailable)
    }
    fn write(&mut self, offset: u32, value: u32) -> Step<(), I> {
        self.io.write(offset, value).map_err(Error::Unavailable)
    }
    fn gpc_count(&self) -> u32 {
        self.inputs.gpcs.len() as u32
    }
    fn buffer_word(buffer: &Buffer) -> u32 {
        u32::from(buffer.target & 3) | ((buffer.address >> 12) as u32) << 4 | (buffer.flag & 1) << 2
    }

    /// `_nv033207rm`: Graphics+e80 (`_nv032957rm`) supplies 0xf300187f and
    /// MemorySystem+a78 (`_nv045039rm`) reads 0x100c80.
    fn gpc_mmu(&mut self) -> Step<(), I> {
        let word = self.read(0x100c80)?;
        self.write(GPC_BROADCAST + 0x880, 0xf300_187f & word)?;
        self.write(GPC_BROADCAST + 0x890, 0)?; // Graphics+e70 _nv033204rm
        self.write(GPC_BROADCAST + 0x894, 0)
    }

    /// MemorySystem+af0 `_nv045272rm`: +af8 `_nv045271rm` (`_nv045270rm`, then
    /// +b00 `_nv046031rm`) and +b90 `_nv045789rm` (`_nv045788rm`).
    fn memory_system_buffers(&mut self) -> Step<(), I> {
        let buffers = self.inputs.buffers;
        if !self.inputs.gpu_52fc {
            self.write(0x100cc8, Self::buffer_word(&buffers[0]))?;
            self.write(0x100ccc, Self::buffer_word(&buffers[1]))?;
            let word = self.read(0x100cc8)?;
            self.write(0x1facc8, word)?;
            let word = self.read(0x100ccc)?;
            self.write(0x1faccc, word)?;
        }
        // The caller passes the low dword of the first buffer's size.
        let code = match buffers[0].size as u32 {
            0x10000 => 0x20000,
            0x20000 => 0x40000,
            _ => 0, // 0x1000, or the logged default
        };
        let word = self.read(0x100cc4)?;
        self.write(0x100cc4, word & 0xfff9_ffff | code)?;
        let word = self.read(0x100cc4)?;
        self.write(0x1facc4, word)
    }

    /// The inline GPC+8b4/+8b8 writes and Graphics+e88 `_nv033559rm`.
    fn gpc_buffers(&mut self) -> Step<(), I> {
        let buffers = self.inputs.buffers;
        if !self.inputs.gpu_52fc {
            self.write(GPC_BROADCAST + 0x8b4, Self::buffer_word(&buffers[0]))?;
            self.write(GPC_BROADCAST + 0x8b8, Self::buffer_word(&buffers[1]))?;
        }
        let code = match buffers[0].size {
            0x10000 => 1,
            0x20000 => 2,
            _ => 0,
        };
        let word = self.read(GPC_BROADCAST + 0x8b0)?;
        self.write(GPC_BROADCAST + 0x8b0, word & 0xfff9_ffff | code << 17)
    }

    /// Graphics+ce0 `_nv033396rm` with a GPC present: every entry is written.
    fn non_ctx_load(&mut self) -> Step<(), I> {
        let list = self.inputs.non_ctx_load;
        for entry in list.as_chunks::<8>().0 {
            let address = crate::le::idx::u32(entry, 0);
            let data = crate::le::idx::u32(entry, 4);
            self.write(address, data)?;
        }
        Ok(())
    }

    fn wait_idle(&mut self) -> Step<NvStatus, I> {
        wait_idle(self.io, &self.inputs.idle())
    }

    /// Graphics+ea8 `_nv033420rm`: eight 3-bit entries per word, one entry per
    /// TPC in tile-map order, numbered within its GPC.
    fn tile_map(&mut self, total: u32) -> Step<(), I> {
        let map = self.inputs.tile_map;
        let mut entry = 0u32;
        for word_index in 0..self.inputs.tile_words {
            let mut word = 0u32;
            for position in 0..8 {
                // The number of earlier entries of the same owner. At most 96
                // entries exist (`refusal`), so no table of counts is kept.
                let value = if entry < total {
                    let owner = map[entry as usize];
                    map[..entry as usize]
                        .iter()
                        .filter(|&&earlier| earlier == owner)
                        .count() as u32
                } else {
                    0
                };
                word |= (value & 7) << (4 * position);
                entry += 1;
            }
            self.write(GPC_BROADCAST + 0x980 + 4 * word_index, word)?;
        }
        Ok(())
    }

    /// `_nv033643rm`.
    fn tpc_counts(&mut self) -> Step<NvStatus, I> {
        let inputs = *self.inputs;
        if !inputs.three_d || inputs.grinfo_548 == 0 {
            return Ok(NvStatus::OK);
        }
        let total = inputs.grinfo_554; // Graphics+ca8; Graphics+1070 returns 0
        if total == 0 {
            return Ok(INVALID_STATE);
        }
        self.tile_map(total)?;
        let mut uniform = false;
        for record in &inputs.gpcs[..inputs.grinfo_548 as usize] {
            if inputs.grinfo_55c != record.word_4 {
                if record.graphics_tpc_count > record.word_4 {
                    return Ok(GENERIC);
                }
                if record.word_4 != 0 {
                    uniform = true;
                }
            }
        }
        // The word at _nv053876rm[total - 1]: 2^23 / total rounded up.
        let share = (1u32 << 23).div_ceil(total) & 0xff_ffff;
        for index in 0..inputs.grinfo_548 {
            let record = inputs.gpcs[index as usize];
            // Graphics+1078 returns 0, so the record's own count is used.
            let count = if uniform {
                inputs.grinfo_55c
            } else {
                record.graphics_tpc_count
            };
            // Graphics+eb0 _nv033424rm.
            self.write(
                gpc(index) + 0x914,
                inputs.grinfo_544 << 8 & 0xf00 | count & 0xf,
            )?;
            self.write(
                gpc(index) + 0x910,
                total & 0x1ff | (record.word_4 & 0xf) << 16,
            )?;
            self.write(gpc(index) + 0x918, share)?;
        }
        self.write(PPC_BROADCAST + 0x1d4, share)?;
        Ok(NvStatus::OK)
    }

    /// MemorySystem+b10 `_nv044754rm`.
    fn ltc_count(&mut self) -> Step<u32, I> {
        Ok(self.read(0x12006c)? & 0x1f)
    }

    /// Graphics+c20 `_nv033278rm`. Its status is not used by the caller.
    fn floorsweep(&mut self) -> Step<(), I> {
        let inputs = *self.inputs;
        // _nv033609rm: the first PPC unit of the first GPC, whatever its record counts.
        if inputs.grinfo_548 != 0 && inputs.three_d {
            let word = self.read(ppc(0, 0) + 0x18)?;
            self.write(ppc(0, 0) + 0x18, word | 1)?;
        }
        if self.tpc_counts()? != NvStatus::OK {
            return Ok(());
        }
        // Graphics+fb8 _nv033291rm.
        for (source, target) in super::nvlink_gv100::GPC_MMU_LTCS_MIRRORS {
            let word = self.read(source)?;
            self.write(target, word)?;
        }
        if inputs.three_d {
            // Graphics+fc0 _nv033281rm.
            let count = self.ltc_count()? & 0xf;
            let word = self.read(0x408850)?;
            self.write(0x408850, word & 0xffff_fff0 | count)?;
            let word = self.read(0x408958)?;
            self.write(0x408958, word & 0xffff_fff0 | count)?;
            // Graphics+fd8 _nv033393rm.
            let mut value = 0u32;
            for index in 0..inputs.grinfo_548 {
                let word = self.read(gpc(index) + 0xc50)?;
                value |= (word & 0xf) << ((4 * index) & 31);
            }
            self.write(GPC_BROADCAST + 0x1d0, value)?;
        }
        Ok(())
    }

    /// Graphics+f48 `_nv032226rm` -> `_nv032225rm` -> `_nv032224rm`.
    fn exception_enables(&mut self) -> Step<(), I> {
        let three_d = self.inputs.three_d;
        if three_d {
            // Graphics+f50 _nv032215rm; +f58 and +f60 are empty.
            let word = self.read(0x40584c)?;
            self.write(0x40584c, word | 2)?;
        }
        self.write(0x404000, ENABLE)?;
        self.write(0x404600, ENABLE)?;
        if three_d {
            self.write(0x408030, ENABLE)?;
            self.write(0x406018, ENABLE)?;
        }
        self.write(0x404490, ENABLE)?;
        self.write(0x407020, 0x4000_0000)?;
        if three_d {
            self.write(0x405840, ENABLE)?;
            self.write(0x405844, 0xff_ffff)?;
        }
        Ok(())
    }

    /// The shared shape of `_nv031833rm`, `_nv031876rm` and `_nv031879rm`:
    /// every TPC must read back clear under `mask` at `offset`.
    fn verify(&mut self, offset: u32, mask: u32, line: u32) -> Step<bool, I> {
        self.io.timeout_start().map_err(Error::Unavailable)?;
        let mut check = NvStatus::OK;
        for index in 0..self.gpc_count() {
            for unit in 0..self.inputs.gpcs[index as usize].tpc_count {
                while self.read(tpc(index, unit) + offset)? & mask != 0 {
                    if check == TIMEOUT {
                        return Ok(false);
                    }
                    check = self.io.timeout_check(line).map_err(Error::Unavailable)?;
                    self.io.yield_now().map_err(Error::Unavailable)?;
                }
            }
        }
        Ok(true)
    }

    /// Graphics+750, +7c0, +7d0, +7d8, +7e0 (`_nv031926rm`, `_nv031920rm`,
    /// `_nv031922rm`, `_nv031915rm`, `_nv031918rm`); +770, +648 and +7f8..+810
    /// are empty.
    fn features(&mut self) -> Step<(), I> {
        // (override byte index, FECS word bit, TPC offset, value, mask, line)
        const STEPS: [(usize, u32, u32, u32, u32, u32); 3] = [
            (0, 0x1000, 0x354, 0xff, 0xff, 0x773),
            (2, 0x2000, 0x368, 3, 3, 0x82f),
            (4, 0x4000, 0x620, 3, 3, 0x861),
        ];
        let properties = self.inputs.grmgr_28b;
        for (step, (index, bit, offset, value, mask, line)) in STEPS.into_iter().enumerate() {
            let allowed = properties[index + 1] != 0;
            // GraphicsManager+1e8, +1f8, +1f0: the FECS word or the override.
            let wanted = self.read(0x409660)? & bit != 0 || properties[index] != 0;
            let mut feature = Feature {
                wanted,
                done: false,
                allowed,
            };
            if wanted && !allowed {
                feature.wanted = false;
            } else if wanted {
                self.write(TPC_BROADCAST + offset, value)?;
                feature.done = self.verify(offset, mask, line)?;
            }
            self.outputs.features[step] = feature;
        }
        // The fourth step with Graphics+15c9 set: marked done without a write.
        let allowed = properties[7] != 0;
        let wanted = self.read(0x409660)? & 0x20000 != 0 || properties[6] != 0;
        self.outputs.features[3] = Feature {
            wanted: wanted && allowed,
            done: wanted && allowed,
            allowed,
        };
        // The fifth: GraphicsManager+1e0 (_nv033906rm) returns 0.
        self.outputs.features[4] = Feature {
            wanted: false,
            done: false,
            allowed: properties[9] != 0,
        };
        Ok(())
    }

    /// `_nv032397rm`, then the per-GPC loop of `_nv033298rm` with Graphics+270
    /// (`_nv032403rm`) and Graphics+bc8 (`_nv033549rm`) twice (Graphics+ef8).
    fn unit_enables(&mut self) -> Step<(), I> {
        let inputs = *self.inputs;
        if inputs.three_d {
            for index in 0..inputs.grinfo_548 {
                for unit in 0..inputs.gpcs[index as usize].ppc_count {
                    self.write(ppc(index, unit) + 0x38, ENABLE)?;
                }
            }
        }
        for index in 0..self.gpc_count() {
            let record = inputs.gpcs[index as usize];
            let base = gpc(index);
            if inputs.three_d && record.graphics_tpc_count != 0 {
                self.write(base + 0x420, ENABLE)?;
                self.write(base + 0x900, ENABLE)?;
                self.write(base + 0x824, ENABLE)?;
            }
            self.write(base + 0x1028, ENABLE)?;
            for unit in 0..record.tpc_count {
                let base_tpc = tpc(index, unit);
                self.write(base_tpc + 0x508, 0xffff_ffff)?;
                self.write(base_tpc + 0x50c, 0xffff_ffff)?;
                if inputs.three_d && unit < record.graphics_tpc_count {
                    self.write(base + 0x84, ENABLE)?;
                }
                self.write(base_tpc + 0x430, 0x403f_0000)?;
                for half in 0..2 {
                    self.write(base_tpc + 0x610, 1)?;
                    self.write(base_tpc + 0x72c + (half << 7), 4)?;
                }
            }
            self.write(base + 0x2c90, 0xffff_ffff)?;
            self.write(base + 0x2c94, 0xffff_ffff)?;
        }
        Ok(())
    }

    /// Graphics+bb8 `_nv033185rm`; MemorySystem+b08 `_nv044740rm` is the LTC count.
    fn ltc_enables(&mut self) -> Step<(), I> {
        if !self.inputs.three_d {
            return Ok(());
        }
        let count = self.ltc_count()?;
        let mut base = 0x410144u32;
        for _ in 0..count {
            self.write(base, 0x4000_0000)?;
            self.write(base.wrapping_sub(0xd4), 0x4000_0000)?;
            self.write(base.wrapping_add(0xc0), 0xffff_ffff)?;
            self.write(base.wrapping_add(0xc4), 0xffff_ffff)?;
            base = base.wrapping_add(self.inputs.gr_188c);
        }
        Ok(())
    }

    /// `_nv033722rm` after the ZBC service, with Graphics+1593 clear again.
    fn zbc_power(&mut self) -> Step<NvStatus, I> {
        lpwr_033722(self.io, &self.inputs.lpwr(), false)
    }

    fn body(&mut self) -> Step<NvStatus, I> {
        let inputs = *self.inputs;
        self.gpc_mmu()?;
        self.memory_system_buffers()?;
        self.gpc_buffers()?;
        self.non_ctx_load()?;
        // Graphics+10c0 _nv033629rm.
        if let Ok(table) = self.io.vbios_overrides().map_err(Error::Unavailable)? {
            if table.version >= 0x20 && table.count != 0 {
                return Err(Error::Unsupported("VBIOS register override entries"));
            }
        }
        self.io.timeout_start().map_err(Error::Unavailable)?;
        self.wait_idle()?;
        // KernelGraphics+198 _nv041053rm(gpu, kernel graphics, 0) with +180 _nv041021rm.
        let word = self.read(0x409044)? & 0x7fff_ffff;
        self.write(0x409044, word)?;
        self.outputs.kgr_1a9 = false;
        self.floorsweep()?;
        self.write(0x400500, 0x10001)?;
        self.write(0x400100, 0xffff_ffff)?;
        self.write(0x40013c, 0xffff_ffff)?;
        if inputs.gpu_911 {
            self.write(0x400124, 2)?;
        }
        self.write(0x409c24, 0xe0002)?; // Graphics+bf0 _nv032221rm
        self.exception_enables()?;
        self.features()?;
        self.unit_enables()?;
        self.ltc_enables()?;
        for offset in [0x400108, 0x400138, 0x400118, 0x400130] {
            self.write(offset, 0xffff_ffff)?;
        }
        self.write(0x40011c, 0xffff_ffff)?; // Graphics+4e0 _nv032727rm
        self.write(0x400134, 0xffff_ffff)?; // Graphics+4e8 _nv032725rm

        // Graphics+10b0 (_nv033425rm) returns 0, so Graphics+15a2 changes nothing here.
        if inputs.grinfo_528 != 0 {
            let word = self.read(0x400610)?;
            self.write(0x400610, word & inputs.grinfo_528)?;
        }
        let mut result = NvStatus::OK;
        if inputs.three_d {
            self.io.zbc_tables(0).map_err(Error::Unavailable)?;
            result = self.zbc_power()?;
        }
        // Graphics+d90 _nv033075rm: bits 7:0 of TPC+330 over the Graphics+ef8 count.
        let word = self.read(TPC_BROADCAST + 0x330)?;
        self.outputs.grinfo_608 = (word & 0xff) / 2;
        // Graphics+1230 _nv033717rm(gpu, graphics, 1).
        let word = self.read(GPC_BROADCAST + 0x8a4)?;
        self.write(GPC_BROADCAST + 0x8a4, word | 0x300_0000)?;
        self.outputs.grinfo_614 = 0; // Graphics+1400 _nv033448rm
                                     // _nv037825rm: the GV100 function at Graphics+14c8 (_nv033561rm) returns 0x56.
        if inputs.base_38 != 0xffff_ffff {
            return Ok(NOT_SUPPORTED);
        }
        Ok(result)
    }
}

/// `_nv033298rm(gpu, graphics, &timeout, 1)` for a GV100.
pub fn run<I: Io>(io: &mut I, inputs: &Inputs<'_>) -> Result<Completion, Error<I::Unavailable>> {
    if let Some(text) = refusal(inputs) {
        return Err(Error::Unsupported(text));
    }
    let mut run = Run {
        io,
        inputs,
        outputs: Outputs::default(),
    };
    let status = run.body()?;
    Ok(Completion {
        status,
        outputs: run.outputs,
    })
}

/// The children of `_nv033664rm` besides `_nv033298rm`, and the instance
/// bookkeeping of `_nv033665rm`.
pub trait LoadIo: Io {
    /// The log and assertion pair after a failed `_nv033298rm`.
    fn report_init_error(&mut self, status: NvStatus) -> Result<(), Self::Unavailable>;
    /// `_nv027641rm(gpu, Graphics+15e8)`.
    fn fecs_027641(&mut self) -> Result<(), Self::Unavailable>;
    /// The function at +80 of the Graphics+15f0 object (`_nv029884rm`).
    fn gpccs_method_80(&mut self) -> Result<(), Self::Unavailable>;
    /// `_nv033505rm(gpu, graphics)`: `gpu::clock_gating`.
    fn clock_gating_033505(&mut self) -> Result<(), Self::Unavailable>;
}

/// Why `gr_load::Services` could not continue.
#[derive(Debug, PartialEq, Eq)]
pub enum ChildError<E> {
    Unsupported(&'static str),
    Unavailable(E),
}

struct Children<'a, 'b, I: LoadIo> {
    io: &'b mut I,
    inputs: &'b Inputs<'a>,
    outputs: Outputs,
}

impl<I: LoadIo> gr_load::Services for Children<'_, '_, I> {
    type Unavailable = ChildError<I::Unavailable>;
    fn read_control(&mut self) -> Result<u32, Self::Unavailable> {
        self.io.read(0x400500).map_err(ChildError::Unavailable)
    }
    fn write_control(&mut self, value: u32) -> Result<(), Self::Unavailable> {
        self.io
            .write(0x400500, value)
            .map_err(ChildError::Unavailable)
    }
    fn prepare_033468(&mut self) -> Result<(), Self::Unavailable> {
        Err(ChildError::Unsupported("_nv033468rm"))
    }
    fn initialize_033298(&mut self) -> Result<NvStatus, Self::Unavailable> {
        match run(self.io, self.inputs) {
            Ok(completion) => {
                self.outputs = completion.outputs;
                Ok(completion.status)
            }
            Err(Error::Unsupported(text)) => Err(ChildError::Unsupported(text)),
            Err(Error::Unavailable(error)) => Err(ChildError::Unavailable(error)),
        }
    }
    fn report_init_error(&mut self, status: NvStatus) -> Result<(), Self::Unavailable> {
        self.io
            .report_init_error(status)
            .map_err(ChildError::Unavailable)
    }
    fn falcon_027641(&mut self) -> Result<(), Self::Unavailable> {
        self.io.fecs_027641().map_err(ChildError::Unavailable)
    }
    fn query_c78(&mut self) -> Result<u32, Self::Unavailable> {
        Ok(self.inputs.gpcs.len() as u32)
    }
    fn falcon_method_80(&mut self) -> Result<(), Self::Unavailable> {
        self.io.gpccs_method_80().map_err(ChildError::Unavailable)
    }
    fn finish_033505(&mut self) -> Result<(), Self::Unavailable> {
        self.io
            .clock_gating_033505()
            .map_err(ChildError::Unavailable)
    }
    fn method_1428(&mut self, _flags: u32) -> Result<(), Self::Unavailable> {
        Err(ChildError::Unsupported("Graphics+1428"))
    }
    fn method_1438(&mut self, _flags: u32) -> Result<(), Self::Unavailable> {
        Err(ChildError::Unsupported("Graphics+1438"))
    }
    fn quiesce_for_teardown(&mut self) -> Result<(), Self::Unavailable> {
        Err(ChildError::Unsupported(
            "Graphics unload is not implemented",
        ))
    }
}

/// What `_nv033665rm` leaves in the Graphics object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Loaded {
    /// Status of `_nv033664rm`. `_nv033665rm` itself returns 0 whatever this is.
    pub status: NvStatus,
    /// Graphics+1591: set only when `_nv033664rm` returned 0.
    pub gr_1591: bool,
    /// Graphics+1620: 1 whenever the body ran.
    pub gr_1620: bool,
    pub outputs: Outputs,
}

/// `_nv033665rm(gpu, graphics, flags)` for Graphics instance 0 without MIG.
///
/// `done` is bit 0 of the dword at +25c of the GraphicsManager record: when
/// set the original returns 0 without touching anything, and so does this.
/// Bit 2 of `flags` selects `_nv033468rm`, which was not compared and is
/// refused. Graphics+15ab, +1595 and +15d3 only matter with that bit.
pub fn load<I: LoadIo>(
    io: &mut I,
    inputs: &Inputs<'_>,
    flags: u32,
    done: bool,
) -> Result<Option<Loaded>, Error<I::Unavailable>> {
    if done {
        return Ok(None);
    }
    if flags & 4 != 0 {
        return Err(Error::Unsupported("load flag 4 (_nv033468rm)"));
    }
    if let Some(text) = refusal(inputs) {
        return Err(Error::Unsupported(text));
    }
    io.timeout_start().map_err(Error::Unavailable)?;
    let configuration = gr_load::Configuration {
        field_15ab: false,
        field_1595: false,
        field_15d3: false,
        field_15e5: false,
    };
    let children = Children {
        io,
        inputs,
        outputs: Outputs::default(),
    };
    let mut parent = gr_load::Load::new(children, configuration, false);
    let result = parent.run(flags);
    let outputs = parent.services().outputs;
    let status = match result {
        Ok(()) => NvStatus::OK,
        Err(gr_load::Error::Executed(status)) => status,
        Err(gr_load::Error::Unavailable(ChildError::Unsupported(text))) => {
            return Err(Error::Unsupported(text))
        }
        Err(gr_load::Error::Unavailable(ChildError::Unavailable(error))) => {
            return Err(Error::Unavailable(error))
        }
        Err(gr_load::Error::State) => return Err(Error::Unsupported("load parent state")),
    };
    Ok(Some(Loaded {
        status,
        gr_1591: parent.field_1591(),
        gr_1620: true,
        outputs,
    }))
}

#[cfg(test)]
#[path = "gr_load_sequence_tests.rs"]
pub(crate) mod tests;
