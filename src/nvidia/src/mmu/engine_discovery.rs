//! Original device-info/PBDMA discovery and 100-byte engine records.
//! Reading/decoding topology never allocates a channel or establishes readiness.
use crate::gpu::{registers::RegisterIo, RuntimeVariant};
use nv_rs_abi::NvStatus;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Backend(NvStatus),
    Runtime,
    PbdmaCount,
    MalformedChain,
    IncompleteChain,
    UnknownEngine,
    RmType,
    NoPbdma,
    Length,
}
#[derive(Clone, Copy, Debug)]
pub struct Metadata {
    pub descriptor: u32,
    pub rc_mask: u32,
    pub mc_index: u32,
    pub name: [u8; 16],
}
#[path = "engine_discovery_data.rs"]
mod data;
pub fn device_class(device_type: u32) -> u32 {
    data::DEVICE_CLASS_MAP
        .get(device_type as usize)
        .copied()
        .unwrap_or(0xb33b1500)
}
pub fn rm_engine_type(descriptor: u32) -> Result<u32, NvStatus> {
    data::RM_TYPES
        .iter()
        .find(|&&(desc, _)| desc == descriptor)
        .map(|&(_, ty)| ty)
        .ok_or(NvStatus::INVALID_ARGUMENT)
}
pub(super) fn metadata_rank(descriptor: u32) -> Result<usize, Error> {
    data::METADATA
        .iter()
        .position(|m| m.descriptor == descriptor)
        .ok_or(Error::UnknownEngine)
}
/// Exact GV100 DATA-entry helpers _nv027812rm and _nv028098rm.
pub fn decode_device_data(raw: u32) -> Result<(u8, u8), Error> {
    decode_device_data_for(raw, Profile::Gv100)
}

#[derive(Clone, Copy)]
pub enum Profile {
    Gv100,
    Gp104,
}

fn decode_device_data_for(raw: u32, profile: Profile) -> Result<(u8, u8), Error> {
    if raw & 0x40000000 != 0 || raw & 4 == 0 {
        Err(Error::MalformedChain)
    } else {
        // GP104 OBJFIFO+4f8 selects `_nv028097rm`, which keeps bits 7:3.
        let fault_mask = match profile {
            Profile::Gv100 => 0x7f,
            Profile::Gp104 => 0x1f,
        };
        Ok((((raw >> 26) & 15) as u8, ((raw >> 3) & fault_mask) as u8))
    }
}
/// Snapshot performs the constructor's actual bounded read order: CFG count,
/// runlist masks, CFG fault-ID base, then64 PTOP device-info words.
pub struct Topology {
    pub pbdma_count: u8,
    pub fault_id_base: u8,
    pub runlist_masks: [u32; 16],
    pub device_words: [u32; 64],
    /// KernelFifo+7c1. The selected GV100 binder _nv005820rm sets it, and the
    /// constructor then skips a device type that has no engine metadata
    /// instead of failing with 0x56. Physical tables contain such devices.
    pub skip_unknown_devices: bool,
}
impl Topology {
    pub const EMPTY: Self = Self {
        pbdma_count: 0,
        fault_id_base: 0,
        runlist_masks: [0; 16],
        device_words: [0; 64],
        skip_unknown_devices: false,
    };

    pub fn read<B: RegisterIo>(io: &mut B, variant: RuntimeVariant) -> Result<Self, Error> {
        let mut snapshot = Self::EMPTY;
        snapshot.read_into(io, variant)?;
        Ok(snapshot)
    }

    /// Fill caller-owned scratch storage without moving a snapshot on the
    /// kernel stack. Only active runlist masks are meaningful. A failed
    /// read leaves partial scratch that must never be published.
    pub(crate) fn read_into(
        &mut self,
        io: &mut impl RegisterIo,
        variant: RuntimeVariant,
    ) -> Result<(), Error> {
        self.read_into_for(io, variant, Profile::Gv100)
    }

    pub(crate) fn read_into_for(
        &mut self,
        io: &mut impl RegisterIo,
        variant: RuntimeVariant,
        profile: Profile,
    ) -> Result<(), Error> {
        if variant != RuntimeVariant::PfMonolithic {
            return Err(Error::Runtime);
        }
        self.skip_unknown_devices = true;
        let count = io.read32(0x2004).map_err(Error::Backend)? & 0xff;
        if count > 16 {
            return Err(Error::PbdmaCount);
        }
        for (i, mask) in self.runlist_masks[..count as usize].iter_mut().enumerate() {
            *mask = io.read32(0x2390 + i as u32 * 4).map_err(Error::Backend)?;
        }
        let fault_id_base = match profile {
            Profile::Gv100 => ((io.read32(0x2004).map_err(Error::Backend)? >> 16) & 0xff) as u8,
            // GP104 OBJFIFO+5e0 selects `_nv027827rm`. The local zero survives.
            Profile::Gp104 => 0,
        };
        for (i, word) in self.device_words.iter_mut().enumerate() {
            *word = io.read32(0x22700 + i as u32 * 4).map_err(Error::Backend)?;
        }
        self.pbdma_count = count as u8;
        self.fault_id_base = fault_id_base;
        Ok(())
    }
    pub fn pbdmas_for_runlist(&self, runlist: u8) -> Result<Pbdmas, Error> {
        if runlist >= 16 || self.pbdma_count > 16 {
            return Err(Error::PbdmaCount);
        }
        let mut out = Pbdmas {
            ids: [0; 2],
            fault_ids: [0; 2],
            count: 0,
        };
        for (id, mask) in self.runlist_masks[..self.pbdma_count as usize]
            .iter()
            .enumerate()
        {
            if mask & (1u32 << runlist) != 0 {
                if out.count == 2 {
                    return Err(Error::PbdmaCount);
                }
                out.ids[out.count as usize] = id as u32;
                out.fault_ids[out.count as usize] = u32::from(self.fault_id_base) + id as u32;
                out.count += 1;
            }
        }
        if out.count == 0 {
            return Err(Error::NoPbdma);
        }
        Ok(out)
    }
    pub fn engines(&self) -> Engines<'_> {
        self.engines_for(Profile::Gv100)
    }

    pub(crate) fn engines_for(&self, profile: Profile) -> Engines<'_> {
        Engines {
            topology: self,
            profile,
            chains: Chains::new(&self.device_words),
            trailing: None,
        }
    }
}
/// The partner copy engines that stock names for GR0 (`kfifoGetEnginePartnerList_GM107`): for
/// each of its two runqueues, the copy engine on GR's runlist that has the PBDMA of that runqueue,
/// after each copy engine took one PBDMA ([`normalize_copy_pbdmas`]). NV2080 engine types.
/// `None`: a failed read, or a table without exactly this shape.
#[inline(never)]
pub fn gr_copy_partners(table: &mut Topology, io: &mut impl RegisterIo) -> Option<[u32; 2]> {
    use crate::gpu::{clock_gating::GRAPHICS_DESCRIPTOR, gp104_framebuffer::CheckedRegisterIo};
    let mut io = CheckedRegisterIo(io);
    table
        .read_into(&mut io, RuntimeVariant::PfMonolithic)
        .ok()?;
    let mut graphics = None;
    for engine in table.engines() {
        let engine = engine.ok()?;
        // A second row for GR0 would leave open which of them has GR0's PBDMAs.
        if engine.descriptor == GRAPHICS_DESCRIPTOR
            && graphics.replace((engine.runlist, engine.pbdmas)).is_some()
        {
            return None;
        }
    }
    let (runlist, lanes) = graphics.filter(|(_, lanes)| lanes.count == 2)?;
    let mut taken = [0u64; 8];
    let mut partners = [0u32; 2];
    let mut seen = 0u64;
    for engine in table.engines() {
        let engine = engine.ok()?;
        if engine.descriptor >> 8 != 0x793ceb {
            // Stock would list any engine here. Only copy engines are known to share GR's runlist.
            if engine.runlist == runlist && engine.descriptor != GRAPHICS_DESCRIPTOR {
                return None;
            }
            continue;
        }
        // Two rows for one copy engine, on any runlist: which of them is right stays open.
        let bit = 1u64.checked_shl(engine.rm_type)?;
        if seen & bit != 0 {
            return None;
        }
        seen |= bit;
        let own = engine.pbdmas.ids.get(..usize::from(engine.pbdmas.count))?;
        let free = take_free_pbdma(&mut taken, own);
        if engine.runlist != runlist {
            continue;
        }
        for (partner, lane) in partners.iter_mut().zip(lanes.ids) {
            if free.map_or_else(|| own.contains(&lane), |id| id == lane) {
                if *partner != 0 {
                    return None;
                }
                *partner = engine.rm_type;
            }
        }
    }
    // One copy engine for both runqueues is not the shape of a GV100 table either.
    (!partners.contains(&0) && partners[0] != partners[1]).then_some(partners)
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pbdmas {
    pub ids: [u32; 2],
    pub fault_ids: [u32; 2],
    pub count: u8,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HardwareEngine {
    pub descriptor: u32,
    pub rm_type: u32,
    pub rc_mask: u32,
    pub mc_index: u32,
    pub name: [u8; 16],
    pub fifo_tag: u8,
    pub runlist: u8,
    pub reset_bit: u8,
    pub interrupt_bit: u8,
    pub device_type: u32,
    pub instance: u8,
    pub mmu_fault_id: u8,
    pub pbdmas: Pbdmas,
}
#[derive(Clone, Copy)]
pub(crate) struct Chain {
    pub(crate) enumeration: Option<u32>,
    pub(crate) device_type: Option<u32>,
    pub(crate) data: Option<u32>,
}
/// Splits the 64 device-info words into chains. A chain ends at the first valid
/// word with bit 31 clear; table end inside a chain is one `IncompleteChain`.
pub(crate) struct Chains<'a> {
    words: &'a [u32; 64],
    index: usize,
    chain: Chain,
}
impl<'a> Chains<'a> {
    pub(crate) fn new(words: &'a [u32; 64]) -> Self {
        Self {
            words,
            index: 0,
            chain: Chain::EMPTY,
        }
    }
}
impl Chain {
    pub(crate) fn push(&mut self, raw: u32) -> Option<Self> {
        match raw & 3 {
            0 => return None,
            1 => self.data = Some(raw),
            2 => self.enumeration = Some(raw),
            3 => self.device_type = Some((raw >> 2) & 0x1fffffff),
            _ => unreachable!(),
        }
        if raw & 0x80000000 == 0 {
            Some(core::mem::replace(self, Self::EMPTY))
        } else {
            None
        }
    }
}
impl Iterator for Chains<'_> {
    type Item = Result<Chain, Error>;
    fn next(&mut self) -> Option<Self::Item> {
        while self.index < 64 {
            let raw = self.words[self.index];
            self.index += 1;
            if let Some(chain) = self.chain.push(raw) {
                return Some(Ok(chain));
            }
        }
        if self.chain.empty() {
            None
        } else {
            self.chain = Chain::EMPTY;
            Some(Err(Error::IncompleteChain))
        }
    }
}
impl Chain {
    pub(crate) const EMPTY: Self = Self {
        enumeration: None,
        device_type: None,
        data: None,
    };
    pub(crate) fn empty(&self) -> bool {
        self.enumeration.is_none() && self.device_type.is_none() && self.data.is_none()
    }
}
pub struct Engines<'a> {
    topology: &'a Topology,
    profile: Profile,
    chains: Chains<'a>,
    trailing: Option<SkippedDevice>,
}
/// Fields a skipped device leaves in the constructor's staging row. The row
/// is reused by the next device, so only a device skipped after the last
/// accepted engine survives: the SOFTWARE record is then written over that
/// row and keeps these columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkippedDevice {
    pub reset_bit: u32,
    pub interrupt_bit: u32,
    pub device_type: u32,
    pub instance: u32,
    pub pbdma_fault_ids: [u32; 2],
}
impl Engines<'_> {
    /// The device skipped after the last accepted engine, once iteration ends.
    pub fn trailing_skipped(&self) -> Option<SkippedDevice> {
        self.trailing
    }
}
impl Chain {
    fn skipped(self, topology: &Topology) -> Option<SkippedDevice> {
        let enumeration = self.enumeration?;
        let runlist = (enumeration >> 21) & 15;
        // The constructor copies the first two matching PBDMA fault IDs.
        let mut pbdma_fault_ids = [0; 2];
        let masks = &topology.runlist_masks[..usize::from(topology.pbdma_count.min(16))];
        for (lane, (id, _)) in pbdma_fault_ids.iter_mut().zip(
            masks
                .iter()
                .enumerate()
                .filter(|(_, mask)| *mask & (1 << runlist) != 0),
        ) {
            *lane = u32::from(topology.fault_id_base) + id as u32;
        }
        Some(SkippedDevice {
            reset_bit: (enumeration >> 9) & 31,
            interrupt_bit: (enumeration >> 15) & 31,
            device_type: self.device_type?,
            instance: (self.data? >> 26) & 15,
            pbdma_fault_ids,
        })
    }
    /// `Ok(None)` is a device the original skips: no engine metadata while
    /// KernelFifo+7c1 is set.
    fn decode(
        self,
        topology: &Topology,
        profile: Profile,
    ) -> Result<Option<HardwareEngine>, Error> {
        let enumeration = self.enumeration.ok_or(Error::IncompleteChain)?;
        let device_type = self.device_type.ok_or(Error::IncompleteChain)?;
        let raw = self.data.ok_or(Error::IncompleteChain)?;
        // _nv027812rm takes the instance from any DATA word. _nv028098rm reads
        // the fault ID only when the ENUM word marks a host engine.
        let instance = ((raw >> 26) & 15) as u8;
        let class = device_class(device_type);
        let descriptor = class & 0xffffff00 | u32::from(instance);
        let Some(metadata) = data::METADATA.iter().find(|m| m.descriptor == descriptor) else {
            if enumeration & 0x20 != 0 {
                decode_device_data_for(raw, profile)?;
            }
            return if topology.skip_unknown_devices {
                Ok(None)
            } else {
                Err(Error::UnknownEngine)
            };
        };
        // Source asserts these validity/host flags before accepting known engine
        // metadata. Checked decoder rejects malformed chains instead.
        if enumeration & 0x38 != 0x38 || (enumeration & 4 == 0 && (enumeration >> 9) & 31 != 0) {
            return Err(Error::MalformedChain);
        }
        let (_, mmu_fault_id) = decode_device_data_for(raw, profile)?;
        let rm_type = rm_engine_type(descriptor).map_err(|_| Error::RmType)?;
        let runlist = ((enumeration >> 21) & 15) as u8;
        Ok(Some(HardwareEngine {
            descriptor,
            rm_type,
            rc_mask: metadata.rc_mask,
            mc_index: metadata.mc_index,
            name: metadata.name,
            fifo_tag: ((enumeration >> 26) & 15) as u8,
            runlist,
            reset_bit: ((enumeration >> 9) & 31) as u8,
            interrupt_bit: ((enumeration >> 15) & 31) as u8,
            device_type,
            instance,
            mmu_fault_id,
            pbdmas: topology.pbdmas_for_runlist(runlist)?,
        }))
    }
}
impl Iterator for Engines<'_> {
    type Item = Result<HardwareEngine, Error>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let chain = match self.chains.next()? {
                Ok(chain) => chain,
                Err(error) => return Some(Err(error)),
            };
            match chain.decode(self.topology, self.profile) {
                Ok(Some(engine)) => {
                    self.trailing = None;
                    return Some(Ok(engine));
                }
                Ok(None) => self.trailing = chain.skipped(self.topology),
                Err(error) => return Some(Err(error)),
            }
        }
    }
}
/// Original table record:16 engine-data words,2 PBDMA IDs,2 fault IDs,
/// count at+80 and16-byte name at+84. Column15 is retained but unnamed.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EngineRecord {
    words: [u32; 21],
    name: [u8; 16],
}
impl EngineRecord {
    pub(super) const EMPTY: Self = Self {
        words: [0; 21],
        name: [0; 16],
    };
    pub(super) fn from_hardware(engine: HardwareEngine) -> Self {
        let mut row = Self::EMPTY;
        row.words[0] = engine.descriptor;
        row.words[1] = u32::from(engine.fifo_tag);
        row.words[2] = engine.rm_type;
        row.words[3] = u32::from(engine.runlist);
        row.words[4] = u32::from(engine.mmu_fault_id);
        row.words[5] = engine.rc_mask;
        row.words[6] = u32::from(engine.reset_bit);
        row.words[7] = u32::from(engine.interrupt_bit);
        row.words[8] = engine.mc_index;
        row.words[9] = engine.device_type;
        row.words[10] = u32::from(engine.instance);
        row.words[12] = 1;
        row.words[16] = engine.pbdmas.ids[0];
        row.words[17] = engine.pbdmas.ids[1];
        row.words[18] = engine.pbdmas.fault_ids[0];
        row.words[19] = engine.pbdmas.fault_ids[1];
        row.words[20] = u32::from(engine.pbdmas.count);
        row.name = engine.name;
        row
    }
    pub(super) fn software_from(source: &Self, staged: Option<SkippedDevice>) -> Self {
        let mut row = Self::EMPTY;
        if let Some(staged) = staged {
            row.words[6] = staged.reset_bit;
            row.words[7] = staged.interrupt_bit;
            row.words[9] = staged.device_type;
            row.words[10] = staged.instance;
            row.words[18] = staged.pbdma_fault_ids[0];
            row.words[19] = staged.pbdma_fault_ids[1];
        }
        row.words[0] = 0x95a6f500;
        row.words[1] = u32::MAX;
        row.words[2] = 0x2d;
        row.words[3] = source.words[3];
        row.words[4] = u32::MAX;
        row.words[16] = source.words[16];
        row.words[17] = source.words[17];
        row.words[20] = source.words[20];
        row.name = *b"SOFTWARE\0\0\0\0\0\0\0\0";
        row
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() != 100 {
            return Err(Error::Length);
        }
        let mut words = [0; 21];
        for (i, word) in words.iter_mut().enumerate() {
            *word = crate::le::idx::u32(bytes, i * 4);
        }
        if words[20] > 2 {
            return Err(Error::PbdmaCount);
        }
        let mut name = [0; 16];
        crate::le::idx::copy(&mut name, &bytes[84..]);
        Ok(Self { words, name })
    }
    pub fn to_bytes(&self) -> [u8; 100] {
        let mut bytes = [0; 100];
        for (i, &word) in self.words.iter().enumerate() {
            crate::le::idx::put_u32(&mut bytes, i * 4, word);
        }
        crate::le::idx::copy(&mut bytes[84..], &self.name);
        bytes
    }
    pub fn descriptor(&self) -> u32 {
        self.words[0]
    }
    pub fn pbdmas(&self) -> &[u32] {
        &self.words[16..16 + self.words[20] as usize]
    }
    /// The first PBDMA word as stored, whatever the count: the busy check
    /// _nv027871rm reads it without looking at the count.
    pub fn first_pbdma_word(&self) -> u32 {
        self.words[16]
    }
    pub fn fault_ids(&self) -> &[u32] {
        &self.words[18..18 + self.words[20] as usize]
    }
    pub fn name(&self) -> &[u8; 16] {
        &self.name
    }
}
/// The first PBDMA of a copy engine that no engine before it took; it is taken now. IDs are below 512.
fn take_free_pbdma(used: &mut [u64; 8], ids: &[u32]) -> Option<u32> {
    let id = ids
        .iter()
        .copied()
        .find(|&id| used[id as usize / 64] & (1u64 << (id % 64)) == 0)?;
    used[id as usize / 64] |= 1u64 << (id % 64);
    Some(id)
}
/// Original _nv027765rm selects the first not-yet-used PBDMA for each copy
/// engine in table order. It changes ID0/count only, retaining fault-ID words
/// exactly as the original; no host scheduler state or HW mapping is modified.
pub fn normalize_copy_pbdmas(records: &mut [EngineRecord]) -> Result<(), Error> {
    for row in records.iter().filter(|r| r.descriptor() >> 8 == 0x793ceb) {
        if row.pbdmas().iter().any(|&id| id >= 512) {
            return Err(Error::PbdmaCount);
        }
    }
    let mut used = [0u64; 8];
    for row in records
        .iter_mut()
        .filter(|r| r.descriptor() >> 8 == 0x793ceb)
    {
        if let Some(id) = take_free_pbdma(&mut used, row.pbdmas()) {
            row.words[16] = id;
            row.words[20] = 1;
        }
    }
    Ok(())
}
/// Validated original data columns0..14. Opaque15 and input-only16/17 are not
/// silently given CPU-source enum meanings; original proprietary selectors differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Column(u8);
impl Column {
    pub fn new(value: u8) -> Result<Self, NvStatus> {
        if value < 15 {
            Ok(Self(value))
        } else {
            Err(NvStatus::NOT_SUPPORTED)
        }
    }
    pub const DESCRIPTOR: Self = Self(0);
    pub const FIFO_TAG: Self = Self(1);
    pub const RUNLIST: Self = Self(3);
    pub const MMU_FAULT: Self = Self(4);
    pub const INTERRUPT_BIT: Self = Self(7);
    pub const MC_ENGINE: Self = Self(8);
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selector {
    Column(Column, u32),
    Index(u32),
    Pbdma(u32),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Translation {
    pub value: u32,
    pub record: usize,
    pub non_host_specific: bool,
}
fn locate(records: &[EngineRecord], selector: Selector) -> Result<usize, NvStatus> {
    match selector {
        Selector::Index(i) => {
            if (i as usize) < records.len() {
                Ok(i as usize)
            } else {
                Err(NvStatus::INVALID_ARGUMENT)
            }
        }
        Selector::Column(column, value) => records
            .iter()
            .position(|r| r.words[column.0 as usize] == value)
            .ok_or(NvStatus(0x57)),
        Selector::Pbdma(id) => records
            .iter()
            .position(|r| r.pbdmas().contains(&id))
            .ok_or(NvStatus(0x57)),
    }
}
pub fn translate(
    records: &[EngineRecord],
    selector: Selector,
    output: Column,
) -> Result<Translation, NvStatus> {
    let record = locate(records, selector)?;
    let row = &records[record];
    Ok(Translation {
        value: row.words[output.0 as usize],
        record,
        non_host_specific: matches!(output.0, 1 | 3 | 11 | 13 | 14) && row.words[12] == 0,
    })
}
pub fn translate_gv100_fault(
    records: &[EngineRecord],
    fault_id: u32,
    max_subcontexts: u32,
    output: Column,
) -> Result<Translation, NvStatus> {
    let gr = translate(
        records,
        Selector::Column(Column::DESCRIPTOR, 0xd334df00),
        Column::MMU_FAULT,
    )?
    .value;
    let id = if fault_id >= gr && fault_id < gr.wrapping_add(max_subcontexts) {
        gr
    } else {
        fault_id
    };
    translate(records, Selector::Column(Column::MMU_FAULT, id), output)
}
/// Exact GetEnginePbdmaIds lookup accepts index or a regular column; its missing
/// row status is INVALID_ARGUMENT, unlike Xlate's OBJECT_NOT_FOUND0x57.
pub fn engine_pbdmas(records: &[EngineRecord], selector: Selector) -> Result<&[u32], NvStatus> {
    if matches!(selector, Selector::Pbdma(_)) {
        return Err(NvStatus::NOT_SUPPORTED);
    }
    let record = locate(records, selector).map_err(|_| NvStatus::INVALID_ARGUMENT)?;
    Ok(records[record].pbdmas())
}

/// Full cached constructor table includes a trailing SOFTWARE row. Hardware-only
/// snapshots must not be passed off as this completed original table.
pub fn hardware_engine_count(records: &[EngineRecord]) -> Result<usize, NvStatus> {
    if records.last().is_some_and(|r| r.descriptor() == 0x95a6f500) {
        Ok(records.len() - 1)
    } else {
        Err(NvStatus(0x40))
    }
}
/// One ordered hardware-reference observation from the completed cached engine
/// table. A clear observation is not full quiescence: fault-buffer draining,
/// FB flush and scheduling ownership are still required before PDB publication.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReferenceObservation {
    BusyPbdma(u32),
    BusyEngine { descriptor: u32, fifo_tag: u32 },
    NoReferencesObserved,
}
pub fn observe_runlist_references<B: RegisterIo>(
    io: &mut B,
    variant: RuntimeVariant,
    records: &[EngineRecord],
    runlist: u8,
    channel: super::gv100_channel::Id,
    tsg: super::gv100_channel::Id,
) -> Result<ReferenceObservation, Error> {
    if variant != RuntimeVariant::PfMonolithic {
        return Err(Error::Runtime);
    }
    if runlist >= 16 {
        return Err(Error::MalformedChain);
    }
    let hardware_count = hardware_engine_count(records).map_err(Error::Backend)?;
    let pbdmas = engine_pbdmas(
        records,
        Selector::Column(Column::RUNLIST, u32::from(runlist)),
    )
    .map_err(Error::Backend)?;
    if pbdmas.iter().any(|&id| id >= 16)
        || records[..hardware_count]
            .iter()
            .any(|r| r.words[3] == u32::from(runlist) && r.words[1] >= 16)
    {
        return Err(Error::MalformedChain);
    }
    for &id in pbdmas {
        let raw = io.read32(0x3080 + id * 4).map_err(Error::Backend)?;
        if super::gv100_channel::pbdma_references_tsg(raw, tsg) {
            return Ok(ReferenceObservation::BusyPbdma(id));
        }
    }
    for row in &records[..hardware_count] {
        if row.words[3] == u32::from(runlist) {
            let tag = row.words[1];
            let raw = io.read32(0x2640 + tag * 8).map_err(Error::Backend)?;
            if super::gv100_channel::engine_references_channel_or_tsg(raw, channel, tsg) {
                return Ok(ReferenceObservation::BusyEngine {
                    descriptor: row.descriptor(),
                    fifo_tag: tag,
                });
            }
        }
    }
    Ok(ReferenceObservation::NoReferencesObserved)
}
#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::{vec, vec::Vec};
    mod oracle {
        include!("engine_discovery_vectors.rs");
    }
    fn records() -> Vec<EngineRecord> {
        oracle::FIXTURE
            .as_chunks::<100>()
            .0
            .iter()
            .map(|r| EngineRecord::from_bytes(r).unwrap())
            .collect()
    }
    fn selector(ty: u8, val: u32) -> Selector {
        match ty {
            16 => Selector::Index(val),
            17 => Selector::Pbdma(val),
            _ => Selector::Column(Column::new(ty).unwrap(), val),
        }
    }
    #[test]
    fn original_instruction_engine_translation_and_pbdma_lookup() {
        let rows = records();
        assert_eq!(hardware_engine_count(&rows), Ok(2));
        for &(input, value, out, status, expected) in oracle::XLATE {
            let actual = translate(&rows, selector(input, value), Column::new(out).unwrap());
            if status == 0 {
                assert_eq!(actual.unwrap().value, expected);
            } else {
                assert_eq!(actual, Err(NvStatus(status)));
            }
        }
        for &(ty, value, status, expected) in oracle::PBDMAS {
            let actual = engine_pbdmas(&rows, selector(ty, value));
            if status == 0 {
                assert_eq!(actual.unwrap(), expected);
            } else {
                assert_eq!(actual, Err(NvStatus(status)));
            }
        }
        for &(fault, max, out, status, expected) in oracle::FAULT {
            let actual = translate_gv100_fault(&rows, fault, max, Column::new(out).unwrap());
            if status == 0 {
                assert_eq!(actual.unwrap().value, expected);
            } else {
                assert_eq!(actual, Err(NvStatus(status)));
            }
        }
        assert!(
            translate(&rows, Selector::Index(2), Column::RUNLIST)
                .unwrap()
                .non_host_specific
        );
        assert_eq!(Column::new(15), Err(NvStatus::NOT_SUPPORTED));
        assert_eq!(Column::new(17), Err(NvStatus::NOT_SUPPORTED));
    }
    #[test]
    fn original_ce_normalizer_preserves_complete_record_bytes() {
        for &(before, after) in oracle::NORMALIZED {
            let mut rows = before
                .as_chunks::<100>()
                .0
                .iter()
                .map(|r| EngineRecord::from_bytes(r).unwrap())
                .collect::<Vec<_>>();
            normalize_copy_pbdmas(&mut rows).unwrap();
            let actual = rows.iter().flat_map(|r| r.to_bytes()).collect::<Vec<_>>();
            assert_eq!(actual, after);
        }
        let mut malformed = records();
        malformed[1].words[16] = 512;
        let old = malformed.clone();
        assert_eq!(
            normalize_copy_pbdmas(&mut malformed),
            Err(Error::PbdmaCount)
        );
        assert_eq!(malformed, old);
    }
    #[test]
    fn extracted_metadata_matches_original_instruction_lookups() {
        for &(ty, expected) in oracle::DEVICE {
            assert_eq!(device_class(ty), expected);
        }
        for &(descriptor, status, expected) in oracle::RM {
            let actual = rm_engine_type(descriptor);
            if status == 0 {
                assert_eq!(actual, Ok(expected));
            } else {
                assert_eq!(actual, Err(NvStatus(status)));
            }
        }
    }
    fn topology() -> Topology {
        let mut words = [0; 64];
        words[..6].copy_from_slice(&[
            0x8000003e | (2 << 21) | (1 << 9) | (2 << 15),
            0x80000003,
            5 | (0x10 << 3),
            0x8000003e | (2 << 26) | (3 << 21) | (7 << 9) | (8 << 15),
            0x80000003 | (19 << 2),
            5 | (2 << 26) | (0x20 << 3),
        ]);
        let mut masks = [0; 16];
        masks[0] = (1 << 2) | (1 << 3);
        masks[1] = 1 << 3;
        Topology {
            pbdma_count: 2,
            fault_id_base: 0x20,
            runlist_masks: masks,
            device_words: words,
            skip_unknown_devices: false,
        }
    }
    #[test]
    fn original_instruction_data_entry_decoder_cases() {
        for &(raw, instance, status, fault) in oracle::DEVICE_DATA {
            let actual = decode_device_data(raw);
            if status == 0 {
                assert_eq!(actual, Ok((instance, fault as u8)));
            } else {
                assert_eq!(actual, Err(Error::MalformedChain));
            }
        }
    }
    #[test]
    fn hardware_chain_decoder_keeps_real_routes_and_static_metadata() {
        let t = topology();
        let mut engines = t.engines();
        let gr = engines.next().unwrap().unwrap();
        let ce = engines.next().unwrap().unwrap();
        assert!(engines.next().is_none());
        assert_eq!(
            (gr.descriptor, gr.rm_type, gr.rc_mask, gr.mc_index),
            (0xd334df00, 1, 0x33, 0x54)
        );
        assert_eq!(
            (
                gr.fifo_tag,
                gr.runlist,
                gr.reset_bit,
                gr.interrupt_bit,
                gr.mmu_fault_id
            ),
            (0, 2, 1, 2, 0x10)
        );
        assert_eq!(
            gr.pbdmas,
            Pbdmas {
                ids: [0, 0],
                fault_ids: [0x20, 0],
                count: 1
            }
        );
        assert_eq!(
            (ce.descriptor, ce.rm_type, ce.fifo_tag, ce.instance),
            (0x793ceb02, 0xb, 2, 2)
        );
        assert_eq!(
            ce.pbdmas,
            Pbdmas {
                ids: [0, 1],
                fault_ids: [0x20, 0x21],
                count: 2
            }
        );
    }
    /// Each read of the table in turn fails, or gives an error word with a low byte that is a valid count.
    #[test]
    fn no_read_of_the_partner_table_can_fail_or_be_an_error_word() {
        struct Bad(usize, Option<(usize, Result<u32, NvStatus>)>);
        impl RegisterIo for Bad {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.0 += 1;
                if let Some((_, answer)) = self.1.filter(|&(bad, _)| bad == self.0) {
                    return answer;
                }
                // GR, CE0 and CE1 of a GV100 in stock's offline run; PBDMA 0 and 1 serve runlist 0.
                const TABLE: [u32; 9] = [
                    0x8006183e, 0x80000003, 0x400205, 0xb4028c3e, 0x8000004f, 0x10407d, 0xb8030e3e,
                    0x8000004f, 0x4104085,
                ];
                Ok(match offset {
                    0x2004 => 0x20000e,
                    0x2390..0x23d0 => 1 << ((offset - 0x2390) / 4).saturating_sub(1),
                    _ => *TABLE.get((offset - 0x22700) as usize / 4).unwrap_or(&0),
                })
            }
            fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
                panic!("a write")
            }
        }
        let mut table = Topology::EMPTY;
        let mut good = Bad(0, None);
        assert_eq!(gr_copy_partners(&mut table, &mut good), Some([9, 10]));
        for bad in 1..=good.0 {
            for answer in [Ok(0xbadf_000e), Err(NvStatus(0x51))] {
                let partners = gr_copy_partners(&mut table, &mut Bad(0, Some((bad, answer))));
                assert_eq!(partners, None, "read {bad} of {}: {answer:?}", good.0);
            }
        }
    }
    struct Io {
        topology: Topology,
        reads: Vec<u32>,
        bad_count: bool,
        fail: Option<u32>,
    }
    impl RegisterIo for Io {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.reads.push(offset);
            if self.fail == Some(offset) {
                return Err(NvStatus(0x51));
            }
            if offset == 0x2004 {
                return Ok((u32::from(self.topology.fault_id_base) << 16)
                    | if self.bad_count {
                        17
                    } else {
                        u32::from(self.topology.pbdma_count)
                    });
            }
            if (0x2390..0x23d0).contains(&offset) {
                return Ok(self.topology.runlist_masks[((offset - 0x2390) / 4) as usize]);
            }
            if (0x22700..0x22800).contains(&offset) {
                return Ok(self.topology.device_words[((offset - 0x22700) / 4) as usize]);
            }
            panic!("unexpected read");
        }
        fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
            panic!("read-only discovery");
        }
    }
    #[test]
    fn actual_bounded_register_read_order_and_failures() {
        let mut io = Io {
            topology: topology(),
            reads: Vec::new(),
            bad_count: false,
            fail: None,
        };
        let snapshot = Topology::read(&mut io, RuntimeVariant::PfMonolithic).unwrap();
        assert_eq!(&io.reads[..4], &[0x2004, 0x2390, 0x2394, 0x2004]);
        assert_eq!(
            &io.reads[4..],
            &(0..64).map(|i| 0x22700 + i * 4).collect::<Vec<_>>()
        );
        assert_eq!(snapshot.engines().count(), 2);
        let before = io.reads.len();
        assert!(matches!(
            Topology::read(&mut io, RuntimeVariant::Vf),
            Err(Error::Runtime)
        ));
        assert_eq!(io.reads.len(), before);
        io.reads.clear();
        io.bad_count = true;
        assert!(matches!(
            Topology::read(&mut io, RuntimeVariant::PfMonolithic),
            Err(Error::PbdmaCount)
        ));
        assert_eq!(io.reads, vec![0x2004]);
        io.bad_count = false;
        io.fail = Some(0x2394);
        assert!(matches!(
            Topology::read(&mut io, RuntimeVariant::PfMonolithic),
            Err(Error::Backend(NvStatus(0x51)))
        ));
        assert_eq!(io.reads.last(), Some(&0x2394));
    }
    #[test]
    fn discovered_runlist_routes_drive_ordered_real_status_reads() {
        struct Status {
            reads: Vec<u32>,
            pbdma: u32,
            engine: u32,
        }
        impl RegisterIo for Status {
            fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
                self.reads.push(offset);
                Ok(if offset >= 0x3080 {
                    self.pbdma
                } else {
                    self.engine
                })
            }
            fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
                panic!("observation never writes");
            }
        }
        let mut io = Status {
            reads: Vec::new(),
            pbdma: 0,
            engine: 0,
        };
        let rows = records();
        let channel = super::super::gv100_channel::Id::new(7).unwrap();
        let tsg = super::super::gv100_channel::Id::new(42).unwrap();
        assert_eq!(
            observe_runlist_references(
                &mut io,
                RuntimeVariant::PfMonolithic,
                &rows,
                3,
                channel,
                tsg
            ),
            Ok(ReferenceObservation::NoReferencesObserved)
        );
        assert_eq!(io.reads, vec![0x3084, 0x2650]);
        io.reads.clear();
        io.pbdma = 0x3000 | 42;
        assert_eq!(
            observe_runlist_references(
                &mut io,
                RuntimeVariant::PfMonolithic,
                &rows,
                3,
                channel,
                tsg
            ),
            Ok(ReferenceObservation::BusyPbdma(1))
        );
        assert_eq!(io.reads, vec![0x3084]);
        io.reads.clear();
        io.pbdma = 0;
        io.engine = 0x2000 | 7;
        assert_eq!(
            observe_runlist_references(
                &mut io,
                RuntimeVariant::PfMonolithic,
                &rows,
                3,
                channel,
                tsg
            ),
            Ok(ReferenceObservation::BusyEngine {
                descriptor: 0x793ceb02,
                fifo_tag: 2
            })
        );
        assert_eq!(io.reads, vec![0x3084, 0x2650]);
        let mut malformed = rows.clone();
        malformed[1].words[1] = 16;
        io.reads.clear();
        assert_eq!(
            observe_runlist_references(
                &mut io,
                RuntimeVariant::PfMonolithic,
                &malformed,
                3,
                channel,
                tsg
            ),
            Err(Error::MalformedChain)
        );
        assert!(io.reads.is_empty());
    }
    #[test]
    fn malformed_chain_routes_and_cached_record_shapes_fail_explicitly() {
        let mut t = topology();
        t.device_words[2] |= 0x40000000;
        assert_eq!(t.engines().next().unwrap(), Err(Error::MalformedChain));
        let mut t = topology();
        t.device_words[1] = 0x80000003 | (99 << 2);
        assert_eq!(t.engines().next().unwrap(), Err(Error::UnknownEngine));
        let mut t = topology();
        t.device_words = [0; 64];
        t.device_words[63] = 0x8000003e;
        assert_eq!(t.engines().next().unwrap(), Err(Error::IncompleteChain));
        let mut t = topology();
        t.runlist_masks = [0; 16];
        assert_eq!(t.engines().next().unwrap(), Err(Error::NoPbdma));
        let mut t = topology();
        t.pbdma_count = 3;
        t.runlist_masks[2] = 1 << 2;
        t.runlist_masks[1] |= 1 << 2;
        assert_eq!(t.engines().next().unwrap(), Err(Error::PbdmaCount));
        let mut record = [0; 100];
        record[80..84].copy_from_slice(&3u32.to_le_bytes());
        assert_eq!(EngineRecord::from_bytes(&record), Err(Error::PbdmaCount));
        assert_eq!(EngineRecord::from_bytes(&record[..99]), Err(Error::Length));
        let rows = records();
        assert_eq!(hardware_engine_count(&rows[..2]), Err(NvStatus(0x40)));
    }
}
