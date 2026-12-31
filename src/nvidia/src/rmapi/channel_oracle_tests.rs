//! Replays the record of the original's channel-object paths
//! (`tools/check_rmapi_channel_binary.py`, `target/rmapi/original-rmapi-channel.txt`)
//! against the node. Compared with no mask, for every request of the record: the ioctl
//! result, every byte of the escape block and of the parameter block, the destruction
//! order (`freed`), the nested buffers of 0x80170d (`list`), the state lines (`tsg`,
//! `chan`), the final images of instance block and USERD (`image`), and every event the
//! original produced, in order: register reads and writes, calls to the open kernel
//! interface layer, BAR2 mappings and page-table updates, and every store into mapped
//! memory.
//!
//! The events come from [`OracleEngine`] and [`OracleOs`], which implement the provider
//! traits (`channel::Engine`, `memory::OsMemory`) the way the original's own leaves act in
//! the oracle's fixture, written in the record's grammar. They are the reference for a
//! real provider. What they take from the record instead of producing it:
//!
//! * the value of a register read (the fixture's answer is an input of the request);
//! * whether an optional read happens: the copy-engine words 0x200 and 0x404030 the first
//!   method-buffer size computation of a world reads and then caches, and which PBDMA and
//!   engine status registers (0x3080 + 4 i, 0x2640 + 8 e) the preempt wait polls for the
//!   group's runlist. The register must still be one of that set, at that position.
//!
//! Not compared: the diagnostics column (assertion and log numbers of the original; A225
//! is an artifact of the fixture, see its `fixture` lines), `purged`, and the world
//! construction in front of each case (stage bodies, UVM entry points: their lines only
//! advance the allocation counter and the client handle index, and the page directory
//! the UVM entry point registers is applied to the address space).
use super::channel::{
    ContextBuffer, Engine, GrObject, Instance, KernelIds, PageDir, Phase, RamfcPolicy,
    CONTEXT_BUFFERS, RUNQUEUES,
};
use super::client::UserWrites;
use super::escape;
use super::gpu::GpuFacts;
use super::memory::{MappingContext, OsMemory, OsToken, VideoRegion};
use super::node::{Call, ControlNode, Step};
use super::providers::class_db::DisplayFuse;
use super::server::Caller;
use super::status;
use super::system::Gpu;
use crate::mmu::ramin::Aperture;
use nv_rs_abi::{CardInfo, NvStatus, PciInfo};
extern crate std;
use std::{
    boxed::Box, cell::RefCell, collections::BTreeMap, collections::BTreeSet, format, rc::Rc,
    string::String, vec::Vec,
};

type Node = ControlNode<8, 1024>;

fn hex(text: &str) -> Vec<u8> {
    if text == "-" {
        return Vec::new();
    }
    (0..text.len() / 2)
        .map(|index| u8::from_str_radix(&text[2 * index..2 * index + 2], 16).unwrap())
        .collect()
}
fn number(text: &str) -> u64 {
    u64::from_str_radix(text, 16).unwrap()
}
fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

/// The fixture's state behind both providers.
#[derive(Default)]
struct Fixture {
    /// Events of the current request, and the record's lines for it.
    events: Vec<String>,
    expected: Vec<String>,
    /// Page allocations: the next token, and the bytes of each live one.
    next: u64,
    bytes: BTreeMap<u64, u64>,
    /// Framebuffer bytes the original's stores left (absent = 0).
    fb: BTreeMap<u64, u8>,
    /// The zombie dummy page; instance blocks come from the heap below it, top-down.
    dummy: Option<u64>,
    instances: BTreeSet<u64>,
    /// BAR2 virtual addresses of method buffers in use, and each group's buffers.
    bar2: BTreeSet<u64>,
    buffers: BTreeMap<u32, [(u64, u64); RUNQUEUES]>,
    /// The instance block that is mapped, with its phase.
    mapped: Option<(u64, Phase)>,
    /// `fixture graphics-info-stub`: 0x20801218 returns INVALID_OBJECT (no GR context).
    graphics_info_stub: bool,
    /// Per-runlist double-buffer toggle (0 or 1), and the currently mapped runlist buffer
    /// `(base, byte offset, entry count)`.
    runlist_toggle: BTreeMap<u32, usize>,
    runlist_active: Option<(u64, u64, u32)>,
}

/// Base of the BAR2 virtual range the original maps method buffers into in the fixture.
const BAR2_METHOD_BASE: u64 = 0x200_0000;
const METHOD_BUFFER_BYTES: u64 = 0x4000;

impl Fixture {
    fn base(token: OsToken) -> u64 {
        0x1_0000_0000 + 0x1000_0000 * token
    }
    /// The record's next line, when it is a read of `register`.
    fn expected_read(&self, register: u32) -> Option<u32> {
        let line = self.expected.get(self.events.len())?;
        let rest = line.strip_prefix(&format!("r {register:x} "))?;
        Some(number(rest) as u32)
    }
    /// A read the original always makes here: the fixture's answer comes from the record.
    fn read(&mut self, register: u32) -> u32 {
        let value = self.expected_read(register).unwrap_or(0);
        self.events.push(format!("r {register:x} {value:x}"));
        value
    }
    /// A read the original makes only in some states (see the module text).
    fn optional_read(&mut self, register: u32) -> bool {
        match self.expected_read(register) {
            Some(value) => {
                self.events.push(format!("r {register:x} {value:x}"));
                true
            }
            None => false,
        }
    }
    fn write(&mut self, register: u32, value: u32) {
        self.events.push(format!("w {register:x} {value:x}"));
    }
    fn store(&mut self, base: u64, offset: u64, size: usize, value: u64) {
        self.events
            .push(format!("m fb {base:x} {offset:x} {size:x} {value:x}"));
        for index in 0..size {
            self.fb
                .insert(base + offset + index as u64, (value >> (8 * index)) as u8);
        }
    }
    fn fill(&mut self, base: u64, offset: u64, length: u64) {
        self.events
            .push(format!("fill fb {base:x} {offset:x} {length:x} 0"));
        for index in 0..length {
            self.fb.remove(&(base + offset + index));
        }
    }
    fn word(&self, address: u64) -> u32 {
        (0..4).fold(0, |value, index| {
            value | u32::from(self.fb.get(&(address + index)).copied().unwrap_or(0)) << (8 * index)
        })
    }
    /// `U.sparse` of the harness: runs of non-zero bytes, merged across gaps below 4.
    fn sparse(&self, base: u64, length: u64) -> String {
        let data: Vec<u8> = (0..length)
            .map(|index| self.fb.get(&(base + index)).copied().unwrap_or(0))
            .collect();
        let mut runs: Vec<(usize, usize)> = Vec::new();
        let mut start = None;
        for (offset, byte) in data.iter().enumerate() {
            if *byte != 0 && start.is_none() {
                start = Some(offset);
            }
            if *byte == 0 {
                if let Some(begin) = start.take() {
                    runs.push((begin, offset));
                }
            }
        }
        if let Some(begin) = start {
            runs.push((begin, data.len()));
        }
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (begin, end) in runs {
            match merged.last_mut() {
                Some(last) if begin - last.1 < 4 => last.1 = end,
                _ => merged.push((begin, end)),
            }
        }
        let runs: Vec<String> = merged
            .iter()
            .map(|(begin, end)| {
                let bytes: String = data[*begin..*end]
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect();
                format!("{begin:x}={bytes}")
            })
            .collect();
        format!("{length:x}:{}", runs.join(","))
    }
    fn ccsr(channel: u32) -> u32 {
        0x80_0000 + 8 * channel
    }
    /// The KernelBus flush: W 0x70000 = 1, R 0x70000.
    fn bus_flush(&mut self) {
        self.write(0x7_0000, 1);
        self.read(0x7_0000);
    }
}

struct OracleOs(Rc<RefCell<Fixture>>);
struct OracleEngine(Rc<RefCell<Fixture>>);

impl OsMemory for OracleOs {
    fn alloc_pages(
        &mut self,
        _: u32,
        count: u64,
        page: u64,
        contiguous: bool,
        cache: u32,
        node: i32,
    ) -> Result<OsToken, NvStatus> {
        let mut fixture = self.0.borrow_mut();
        let token = fixture.next;
        fixture.next += 1;
        fixture.bytes.insert(token, count * 0x1000);
        fixture.events.push(format!(
            "os alloc-pages {count:x} {page:x} {} {cache:x} 1 0 {:x} = {token:x}",
            u8::from(contiguous),
            node as u32
        ));
        Ok(token)
    }
    fn free_pages(&mut self, _: u32, pages: OsToken, count: u64, contiguous: bool, cache: u32) {
        let mut fixture = self.0.borrow_mut();
        fixture.bytes.remove(&pages);
        fixture.events.push(format!(
            "os free-pages {pages:x} {count:x} {} {cache:x}",
            u8::from(contiguous)
        ));
    }
    fn kernel_map(&mut self, _: u32, pages: OsToken, size: u64) -> Result<(), NvStatus> {
        self.0
            .borrow_mut()
            .events
            .push(format!("os kernel-map {pages:x} 0 0 {size:x}"));
        Ok(())
    }
    fn kernel_unmap(&mut self, _: u32, _: OsToken) {
        self.0.borrow_mut().events.push("os kernel-unmap".into());
    }
    fn user_map(&mut self, _: OsToken, _: u64, _: u32, _: u64, _: u32) -> Result<u64, NvStatus> {
        Err(status::NOT_SUPPORTED)
    }
    fn user_unmap(&mut self, _: OsToken, _: u64) {}
    fn match_offset(&mut self, _: OsToken, _: u64) -> Option<u64> {
        None
    }
    fn add_context(&mut self, _: &MappingContext) -> NvStatus {
        status::NOT_SUPPORTED
    }
    fn lock_user_pages(&mut self, _: u64, _: u64, _: bool) -> Result<OsToken, NvStatus> {
        Err(status::NOT_SUPPORTED)
    }
    fn unlock_user_pages(&mut self, _: OsToken, _: u64, _: bool) {}
    fn lookup_user_io(&mut self, _: u64, _: u64) -> NvStatus {
        status::NOT_SUPPORTED
    }
    fn register_user_pages(
        &mut self,
        _: u32,
        _: OsToken,
        _: u64,
        _: bool,
    ) -> Result<OsToken, NvStatus> {
        Err(status::NOT_SUPPORTED)
    }
    fn unregister_user_pages(&mut self, _: u32, _: OsToken, _: u64) {}
    fn reserve_page_tables(&mut self, _: u32, _: u64, _: u64) -> NvStatus {
        status::INSUFFICIENT_RESOURCES
    }
    fn flush_gpu_cache(&mut self, _: u32) -> Result<(), nv_rs_abi::NvStatus> {
        Ok(())
    }
    fn map_video(&mut self, _: u32, _: u64, _: u64, _: i32) -> Result<u64, NvStatus> {
        Err(status::NO_MEMORY)
    }
    fn unmap_video(&mut self, _: u32, _: u64) {}
    /// A store through the kernel mapping of a page allocation.
    fn kernel_write(&mut self, _: u32, pages: OsToken, offset: u64, bytes: &[u8]) -> NvStatus {
        let value = bytes
            .iter()
            .rev()
            .fold(0u64, |value, byte| value << 8 | u64::from(*byte));
        self.0.borrow_mut().events.push(format!(
            "m sys {:x} {offset:x} {:x} {value:x}",
            Fixture::base(pages),
            bytes.len()
        ));
        status::OK
    }
}

impl Engine for OracleEngine {
    fn present(&self, _: u32) -> bool {
        true
    }
    /// No kernel channel exists in the fixture.
    fn kernel_ids(&mut self, _: u32) -> KernelIds {
        KernelIds {
            channel_blocks: 0,
            groups: 0,
            channels: 0x1000,
        }
    }
    /// Graphics and its two copy engines on runlist 0; CE2..CE8 on runlists 6..12 (GV100).
    fn engine_runlist(&mut self, _: u32, engine: u32) -> Option<u32> {
        match engine {
            1 | 9 | 10 => Some(0),
            11..=17 => Some(engine - 5),
            _ => None,
        }
    }
    fn ramfc_policy(&mut self, _: u32) -> RamfcPolicy {
        RamfcPolicy {
            flag_3f9: false,
            engine_mode_84c: Some(2),
            subdevice: 0,
        }
    }
    fn timestamp(&mut self, _: u32) -> [u32; 2] {
        let mut fixture = self.0.borrow_mut();
        let high = fixture.read(0x9410);
        let low = fixture.read(0x9400);
        fixture.read(0x9410);
        [high, low]
    }
    fn dummy_page(&mut self, _: u32) -> Option<u64> {
        self.0.borrow().dummy
    }
    /// The size computation reads the copy-engine words (0x200 and 0x404030 once per
    /// world, 0x104028 each time); then per runqueue four contiguous pages, zeroed through
    /// a kernel mapping; then the two BAR2 page-table updates.
    fn method_buffers_alloc(&mut self, _: u32, group: u32) -> Result<[u64; RUNQUEUES], NvStatus> {
        let mut fixture = self.0.borrow_mut();
        fixture.optional_read(0x200);
        fixture.optional_read(0x40_4030);
        fixture.read(0x10_4028);
        let mut buffers = [(0u64, 0u64); RUNQUEUES];
        for buffer in buffers.iter_mut() {
            let token = fixture.next;
            fixture.next += 1;
            fixture.bytes.insert(token, METHOD_BUFFER_BYTES);
            fixture.events.push(format!(
                "os alloc-pages 4 1000 1 0 1 0 ffffffff = {token:x}"
            ));
            fixture
                .events
                .push(format!("os kernel-map {token:x} 0 0 4000"));
            fixture
                .events
                .push(format!("fill sys {:x} 0 4000 0", Fixture::base(token)));
            fixture.events.push("os kernel-unmap".into());
            buffer.0 = token;
        }
        for buffer in buffers.iter_mut() {
            let mut address = BAR2_METHOD_BASE;
            while fixture.bar2.contains(&address) {
                address += METHOD_BUFFER_BYTES;
            }
            fixture.bar2.insert(address);
            buffer.1 = address;
            fixture.events.push(format!(
                "bar2 pte 1 {:x} {address:x} 4000 9",
                Fixture::base(buffer.0)
            ));
        }
        fixture.buffers.insert(group, buffers);
        Ok([buffers[0].1, buffers[1].1])
    }
    fn method_buffers_free(&mut self, _: u32, group: u32) {
        let mut fixture = self.0.borrow_mut();
        let Some(buffers) = fixture.buffers.remove(&group) else {
            return;
        };
        for (token, address) in buffers {
            fixture.bar2.remove(&address);
            fixture.bytes.remove(&token);
            fixture
                .events
                .push(format!("os free-pages {token:x} 4 1 0"));
        }
    }
    fn instance_alloc(&mut self, _: u32, _: u32) -> Result<Instance, NvStatus> {
        let mut fixture = self.0.borrow_mut();
        let Some(dummy) = fixture.dummy else {
            return Err(status::INVALID_STATE);
        };
        let mut address = dummy - 0x1000;
        while fixture.instances.contains(&address) {
            address -= 0x1000;
        }
        fixture.instances.insert(address);
        fixture
            .events
            .push(format!("bar2 map {address:x} 1000 800"));
        fixture.fill(address, 0, 0x1000);
        fixture.events.push(format!("bar2 unmap {address:x} 800"));
        fixture.read(0x15f8);
        Ok(Instance {
            address,
            aperture: Aperture::Video,
        })
    }
    fn instance_free(&mut self, _: u32, _: u32, instance: Instance) {
        self.0.borrow_mut().instances.remove(&instance.address);
    }
    fn instance_begin(&mut self, _: u32, instance: Instance, phase: Phase) -> NvStatus {
        let mut fixture = self.0.borrow_mut();
        fixture
            .events
            .push(format!("bar2 map {:x} 1000 0", instance.address));
        fixture.mapped = Some((instance.address, phase));
        status::OK
    }
    fn instance_end(&mut self, _: u32, instance: Instance, phase: Phase) {
        let mut fixture = self.0.borrow_mut();
        let flags = u32::from(phase == Phase::Directory);
        fixture
            .events
            .push(format!("bar2 unmap {:x} {flags:x}", instance.address));
        fixture.mapped = None;
    }
    fn instance_flush(&mut self, _: u32, instance: Instance) {
        self.0
            .borrow_mut()
            .events
            .push(format!("bar2 remap {:x}", instance.address));
    }
    fn instance_zero(&mut self, _: u32, instance: Instance, offset: u32, bytes: u32) -> NvStatus {
        self.0
            .borrow_mut()
            .fill(instance.address, u64::from(offset), u64::from(bytes));
        status::OK
    }
    fn instance_write(&mut self, _: u32, instance: Instance, words: &[(u32, u32)]) -> NvStatus {
        let mut fixture = self.0.borrow_mut();
        for (offset, value) in words {
            fixture.store(instance.address, u64::from(*offset), 4, u64::from(*value));
        }
        status::OK
    }
    fn instance_write64(
        &mut self,
        _: u32,
        instance: Instance,
        offset: u32,
        value: u64,
    ) -> NvStatus {
        self.0
            .borrow_mut()
            .store(instance.address, u64::from(offset), 8, value);
        status::OK
    }
    fn instance_modify(
        &mut self,
        _: u32,
        instance: Instance,
        offset: u32,
        clear: u32,
        set: u32,
    ) -> NvStatus {
        let mut fixture = self.0.borrow_mut();
        let old = fixture.word(instance.address + u64::from(offset));
        fixture.store(
            instance.address,
            u64::from(offset),
            4,
            u64::from(old & !clear | set),
        );
        status::OK
    }
    fn userd_clear(&mut self, _: u32, address: u64, bytes: u32) -> NvStatus {
        let mut fixture = self.0.borrow_mut();
        fixture
            .events
            .push(format!("bar2 map {address:x} {bytes:x} 800"));
        fixture.fill(address, 0, u64::from(bytes));
        fixture.events.push(format!("bar2 unmap {address:x} 800"));
        status::OK
    }
    fn bind(&mut self, _: u32, channel: u32, word: u32) -> NvStatus {
        self.0.borrow_mut().write(0x80_0000 + 8 * channel, word);
        status::OK
    }
    fn enable(&mut self, _: u32, channel: u32, _: Instance) -> NvStatus {
        let mut fixture = self.0.borrow_mut();
        let register = Fixture::ccsr(channel) + 4;
        let value = fixture.read(register);
        fixture.write(register, value | 0x400);
        fixture.read(register);
        status::OK
    }
    fn disable(&mut self, _: u32, channel: u32) -> NvStatus {
        let mut fixture = self.0.borrow_mut();
        let register = Fixture::ccsr(channel) + 4;
        let value = fixture.read(register);
        fixture.write(register, value | 0x800);
        status::OK
    }
    fn channel_idle(&mut self, _: u32, channel: u32) {
        let mut fixture = self.0.borrow_mut();
        let reg = Fixture::ccsr(channel) + 4;
        if fixture.read(reg) & 1 != 0 {
            // chandesIsolateOnDestruct: 2 extra reads on a CE runlist, 3 on GR (when the
            // next event is not followed by w <reg> 801).
            for _ in 0..2 {
                fixture.optional_read(reg);
            }
            // GR runlist has a 4th read (not immediately followed by w <reg> 801).
            let next_is_r = fixture.expected_read(reg).is_some();
            let after_is_w = fixture
                .expected
                .get(fixture.events.len() + 1)
                .is_some_and(|l| l.starts_with(&format!("w {reg:x} ")));
            if next_is_r && !after_is_w {
                let after2_is_w = fixture
                    .expected
                    .get(fixture.events.len() + 2)
                    .is_some_and(|l| l.starts_with(&format!("w {reg:x} ")));
                if !after2_is_w {
                    fixture.optional_read(reg);
                }
            }
        }
    }
    fn unbind(&mut self, _: u32, channel: u32) -> NvStatus {
        self.0.borrow_mut().write(Fixture::ccsr(channel), 0);
        status::OK
    }
    fn channel_status(&mut self, _: u32, channel: u32) -> u32 {
        self.0.borrow_mut().read(Fixture::ccsr(channel) + 4)
    }
    fn bus_flush(&mut self, _: u32) {
        self.0.borrow_mut().bus_flush();
    }
    fn runlist_flush(&mut self, _: u32) {
        self.0.borrow_mut().read(0x2100);
    }
    fn runlist_begin(&mut self, _: u32, runlist: u32) -> NvStatus {
        let mut fixture = self.0.borrow_mut();
        let pair = match runlist {
            0 => [0x7_fdf6_0000u64, 0x7_fdf8_0000],
            6 => [0x7_fdf2_0000, 0x7_fdf4_0000],
            7 => [0x7_fdde_0000, 0x7_fde0_0000],
            _ => return status::INVALID_STATE,
        };
        let slot = fixture.runlist_toggle.entry(runlist).or_insert(0);
        let base = pair[*slot];
        *slot ^= 1;
        fixture.events.push(format!("bar2 map {base:x} 20000 0"));
        fixture.runlist_active = Some((base, 0, 0));
        status::OK
    }
    fn runlist_group(&mut self, _: u32, header: [u32; 4]) -> NvStatus {
        let mut fixture = self.0.borrow_mut();
        let Some((base, offset, entries)) = fixture.runlist_active else {
            return status::INVALID_STATE;
        };
        for (i, word) in header[..3].iter().enumerate() {
            fixture.store(base, offset + 4 * i as u64, 4, u64::from(*word));
        }
        fixture.runlist_active = Some((base, offset + 16, entries + 1));
        status::OK
    }
    fn runlist_channel(&mut self, _: u32, entry: [u32; 4]) -> NvStatus {
        let mut fixture = self.0.borrow_mut();
        let Some((base, offset, entries)) = fixture.runlist_active else {
            return status::INVALID_STATE;
        };
        for (i, word) in entry.iter().enumerate() {
            fixture.store(base, offset + 4 * i as u64, 4, u64::from(*word));
        }
        fixture.runlist_active = Some((base, offset + 16, entries + 1));
        status::OK
    }
    fn runlist_submit(&mut self, _: u32, runlist: u32) -> NvStatus {
        let mut fixture = self.0.borrow_mut();
        let Some((base, _, entries)) = fixture.runlist_active.take() else {
            return status::INVALID_STATE;
        };
        fixture.events.push(format!("bar2 unmap {base:x} 0"));
        fixture.write(0x2270, (base >> 12) as u32);
        fixture.write(0x2274, (runlist << 20) | entries);
        status::OK
    }
    fn timeslice_fields(&mut self, _: u32, _: u64) -> Result<(u8, u8), NvStatus> {
        Err(status::NOT_SUPPORTED)
    }
    fn set_timeslice(&mut self, _: u32, _: Option<u32>, group: u32, microseconds: u64) -> NvStatus {
        self.0.borrow_mut().events.push(format!(
            "unverified set-timeslice {group:x} {microseconds:x}"
        ));
        status::OK
    }
    /// W 0x2634; with the wait: the PBDMA and engine status registers of the group's
    /// runlist, the fault-buffer pointers, and the bus flush.
    fn preempt_group(&mut self, _: u32, group: u32, wait: bool, _: Option<u32>) -> NvStatus {
        let mut fixture = self.0.borrow_mut();
        fixture.write(0x2634, 0x0100_0000 | group);
        if !wait {
            return status::OK;
        }
        for register in (0x3080..0x30c0).step_by(4) {
            fixture.optional_read(register);
        }
        for register in (0x2640..0x26c0).step_by(8) {
            fixture.optional_read(register);
        }
        fixture.read(0x10_0e2c);
        fixture.read(0x10_0e30);
        fixture.read(0x10_0e2c);
        status::OK
    }
    fn video_notify_begin(&mut self, _: u32, address: u64, size: u64) -> NvStatus {
        self.0
            .borrow_mut()
            .events
            .push(format!("bar2 map {address:x} {size:x} 2"));
        status::OK
    }
    fn video_notify_write(&mut self, _: u32, address: u64, offset: u64, bytes: &[u8]) -> NvStatus {
        let value = bytes
            .iter()
            .rev()
            .fold(0u64, |value, byte| value << 8 | u64::from(*byte));
        self.0
            .borrow_mut()
            .store(address, offset, bytes.len(), value);
        status::OK
    }
    fn video_notify_end(&mut self, _: u32, address: u64) {
        self.0
            .borrow_mut()
            .events
            .push(format!("bar2 unmap {address:x} 0"));
    }
    fn gr_clear_sibling(&mut self, _: u32, group: u32, instance: Instance) {
        let mut fixture = self.0.borrow_mut();
        let addr = instance.address;
        fixture.events.push(format!("bar2 map {addr:x} 1000 0"));
        fixture.store(addr, 0x210, 4, 4);
        fixture.store(addr, 0x214, 4, 0);
        let v = fixture.read(0x2630);
        fixture.write(0x2630, v | 1);
        fixture.write(0x2634, 0x0100_0000 | group);
        for register in (0x3080..0x30c0).step_by(4) {
            fixture.optional_read(register);
        }
        for register in (0x2640..0x26c0).step_by(8) {
            fixture.optional_read(register);
        }
        fixture.read(0x10_0e2c);
        fixture.read(0x10_0e30);
        fixture.read(0x10_0e2c);
        fixture.bus_flush();
        fixture.store(addr, 0xac, 4, 0x2_0000);
        let v = fixture.read(0x2630);
        fixture.write(0x2630, v & !1);
        fixture.events.push(format!("bar2 unmap {addr:x} 0"));
    }
    fn gr_object_alloc(&mut self, _: u32, _: &GrObject) -> NvStatus {
        status::INVALID_STATE
    }
    fn gr_object_free(&mut self, _: u32, _: &GrObject) {}
    fn gr_context_buffers(
        &mut self,
        _: u32,
        _: u32,
        _: &mut [ContextBuffer; CONTEXT_BUFFERS],
    ) -> Result<usize, NvStatus> {
        if self.0.borrow().graphics_info_stub {
            Err(status::INVALID_OBJECT)
        } else {
            Err(status::NOT_SUPPORTED)
        }
    }
}

fn v100() -> Gpu {
    let mut facts = GpuFacts::new(0x1400_00a1, 0x1db5_10de, 0x1249_10de, 0xa1);
    facts.display_fuse = Some(DisplayFuse { jtag: 0xa, fuse: 1 });
    Gpu {
        card: CardInfo {
            valid: 0,
            pci_info: PciInfo {
                domain: 0,
                bus: 0xb3,
                slot: 0,
                function: 0,
                vendor_id: 0x10de,
                device_id: 0x1db5,
            },
            gpu_id: 0xb300,
            interrupt_line: 0xd3,
            reg_address: 0xa900_0000,
            reg_size: 0x100_0000,
            fb_address: 0x3870_0000_0000,
            fb_size: 0x4_0000_0000,
            minor_number: 0,
            dev_name: [0; 10],
        },
        extra: 0,
        excluded: false,
        attached: None,
        facts: Some(facts),
        opens: 0,
    }
}

/// One escape through the node with both providers.
fn run(
    node: &mut Node,
    fixture: &Rc<RefCell<Fixture>>,
    call: &Call,
    request: &[u8],
    params: &mut Vec<u8>,
    nested: &mut [u8],
) -> (i32, Vec<u8>) {
    let mut top = request.to_vec();
    let mut writes = UserWrites::default();
    let result = match node.prepare(call, &mut top) {
        Step::Finish(result) => result,
        Step::Copy { len, .. } => {
            params.resize(params.len().max(len), 0);
            node.execute_full(
                &mut OracleOs(fixture.clone()),
                &mut OracleEngine(fixture.clone()),
                call,
                &mut top,
                &mut params[..len],
                nested,
                &mut writes,
            )
        }
    };
    (result, top)
}

/// Allocates and closes clients of a file of their own until the next client handle the
/// server generates has index `index` (the original's own clients hold those indexes).
fn burn_clients(node: &mut Node, fixture: &Rc<RefCell<Fixture>>, next: &mut u32, index: u32) {
    while *next <= index {
        let kernel = Caller {
            owner: 0xffff,
            pid: 0,
            admin: true,
            gpu_access: 0,
            pinned: false,
        };
        let call = Call {
            caller: kernel,
            escape: escape::RM_ALLOC,
            control_node: true,
        };
        let (_, top) = run(node, fixture, &call, &[0u8; 0x30], &mut Vec::new(), &mut []);
        assert_eq!(word(&top, 8), 0xc1d0_0000 | *next);
        assert_eq!(node.close(kernel.owner), 1);
        *next += 1;
    }
}

const EVENT_KINDS: [&str; 7] = ["r", "w", "os", "bar2", "m", "fill", "copy"];

#[test]
#[ignore = "needs NV_RS_RMAPI_CHANNEL_ORACLE (target/rmapi/original-rmapi-channel.txt)"]
fn compare_original_channel() {
    let path = std::env::var("NV_RS_RMAPI_CHANNEL_ORACLE").expect("NV_RS_RMAPI_CHANNEL_ORACLE");
    let text = std::fs::read_to_string(path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let mut node = Box::new(Node::new());
    let fixture = Rc::new(RefCell::new(Fixture::default()));
    let mut case = String::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut problems: Vec<String> = Vec::new();
    let (mut events_compared, mut states_compared) = (0usize, 0usize);
    // The address space the last `dup_address_space` named: (client, handle).
    let mut dup_space = (0u32, 0u32);
    let mut next_client = 0u32;
    let mut admin = false;
    let mut pid = 0x1092u64;
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        index += 1;
        let fields: Vec<&str> = line.split(' ').collect();
        let (case_name, at) = (case.clone(), index);
        let context = move |detail: String| {
            let shown: String = line.chars().take(70).collect();
            format!("case {case_name} line {at}: {detail}\n    {shown}")
        };
        match fields[0] {
            "#" | "gpu" | "registers" | "attach-reads" | "attach-writes" | "sweep-registers"
            | "sweep-writes" | "sweep-removed" | "sweep" | "stage" | "stage-reads"
            | "stage-writes" | "reserved" | "initialized" | "note" | "ret" | "R"
            | "engine-table" => {}
            "process" => pid = number(fields[1]),
            "admin" => admin = fields[1] == "1",
            "case" => {
                case = fields[1].into();
                *node = Node::new();
                *fixture.borrow_mut() = Fixture::default();
                admin = false;
                pid = 0x1092;
                node.gpus.add(v100()).unwrap();
                node.gpu_open(0).unwrap();
                next_client = 0;
                burn_clients(&mut node, &fixture, &mut next_client, 0);
            }
            "regions" => {
                let parts: Vec<&str> = fields[1].split(':').collect();
                node.gpus.facts_mut(0xb300).unwrap().video = Some(VideoRegion {
                    base: number(parts[0]),
                    last: number(parts[1]),
                });
            }
            "fixture" => match fields[1] {
                "dummy-page" => fixture.borrow_mut().dummy = Some(number(fields[3])),
                "graphics-info-stub" => fixture.borrow_mut().graphics_info_stub = true,
                "context-bound" => {
                    node.classes.channels.set_context_bound(
                        0xc1d0_0001,
                        number(fields[2]) as u32,
                        true,
                    );
                }
                _ => {}
            },
            "op" => match fields[1] {
                "dup_address_space" => {
                    dup_space = (number(fields[3]) as u32, number(fields[4]) as u32);
                }
                "set_page_directory" => {
                    let result = node.classes.set_page_directory(
                        dup_space.0,
                        dup_space.1,
                        Some(PageDir {
                            address: number(fields[3]),
                            entries: number(fields[4]) as u32,
                            sysmem: fields[5] != "1",
                        }),
                    );
                    if result != status::OK {
                        problems.push(context(format!("set_page_directory {result:?}")));
                    }
                }
                "unset_page_directory" => {
                    let _ = node
                        .classes
                        .set_page_directory(dup_space.0, dup_space.1, None);
                }
                _ => {}
            },
            "asserts" => {}
            "call" => {
                // The UVM session's own client holds a handle index.
                if let Some(handle) = fields
                    .get(3)
                    .and_then(|text| u32::from_str_radix(text, 16).ok())
                    .filter(|handle| handle >> 20 == 0xc1d)
                {
                    burn_clients(&mut node, &fixture, &mut next_client, handle & 0xf_ffff);
                }
            }
            kind if EVENT_KINDS.contains(&kind) => {
                // Outside a request: the stage bodies and the UVM entry points. Only the
                // allocation counter matters.
                if fields[0] == "os" && fields[1] == "alloc-pages" {
                    fixture.borrow_mut().next += 1;
                }
            }
            "A" | "F" | "C" => {
                let control_node = fields[1] == "ctl";
                let caller = Caller {
                    owner: 0x1000 + number(fields[2]),
                    pid: pid as u32,
                    admin,
                    gpu_access: 1,
                    pinned: false,
                };
                let request = hex(fields[3]);
                let mut params = hex(fields[4]);
                let returned = number(fields[6]);
                let reply_expected = hex(fields[7]);
                let params_expected = hex(fields[8]);
                let call = Call {
                    caller,
                    escape: match fields[0] {
                        "A" => escape::RM_ALLOC,
                        "F" => escape::RM_FREE,
                        _ => escape::RM_CONTROL,
                    },
                    control_node,
                };
                // The lines that belong to the request.
                let mut expected_events: Vec<String> = Vec::new();
                let mut freed: Option<Vec<u32>> = None;
                let mut states: Vec<&str> = Vec::new();
                let mut list: Option<(Vec<u8>, Vec<u8>)> = None;
                while index < lines.len() {
                    let next = lines[index];
                    let kind = next.split(' ').next().unwrap();
                    if EVENT_KINDS.contains(&kind) {
                        expected_events.push(next.into());
                    } else if let Some(handles) = next.strip_prefix("freed ") {
                        freed = Some(if handles == "-" {
                            Vec::new()
                        } else {
                            handles.split(',').map(|text| number(text) as u32).collect()
                        });
                    } else if matches!(kind, "tsg" | "chan" | "image") {
                        states.push(next);
                    } else if kind == "list" {
                        let parts: Vec<&str> = next.split(' ').collect();
                        list = Some((
                            hex(parts.get(1).copied().unwrap_or("")),
                            hex(parts.get(2).copied().unwrap_or("")),
                        ));
                    } else if kind != "purged" {
                        break;
                    }
                    index += 1;
                }
                let client_alloc = fields[0] == "A" && word(&request, 12) < 2;
                if client_alloc && word(&reply_expected, 40) == 0 {
                    // Clients the original's own components made in between hold the
                    // handle indexes below the one this request got.
                    let wanted = word(&reply_expected, 8) & 0xf_ffff;
                    if wanted > 0 {
                        burn_clients(&mut node, &fixture, &mut next_client, wanted - 1);
                    }
                }
                let mut nested = list.as_ref().map(|list| list.0.clone()).unwrap_or_default();
                node.classes.destroyed.clear();
                {
                    let mut fixture = fixture.borrow_mut();
                    fixture.events.clear();
                    fixture.expected = expected_events.clone();
                }
                let (result, reply) = run(
                    &mut node,
                    &fixture,
                    &call,
                    &request,
                    &mut params,
                    &mut nested,
                );
                *counts.entry(fields[0].into()).or_default() += 1;
                if client_alloc && word(&reply, 40) == 0 {
                    next_client = (word(&reply, 8) & 0xf_ffff) + 1;
                }
                if result != if returned == 0 { 0 } else { -22 } {
                    problems.push(context(format!("ioctl result {result}")));
                }
                if reply != reply_expected {
                    let text: String = reply.iter().map(|byte| format!("{byte:02x}")).collect();
                    problems.push(context(format!(
                        "reply\n    got  {text}\n    want {}",
                        fields[7]
                    )));
                } else if params[..params_expected.len().min(params.len())]
                    != params_expected[..params_expected.len().min(params.len())]
                {
                    let words: Vec<String> = (0..params_expected.len() / 4)
                        .filter(|word| {
                            params[4 * word..4 * word + 4]
                                != params_expected[4 * word..4 * word + 4]
                        })
                        .map(|at| {
                            format!(
                                "+{:x}: {:x} want {:x}",
                                4 * at,
                                word(&params, 4 * at),
                                word(&params_expected, 4 * at)
                            )
                        })
                        .collect();
                    problems.push(context(format!("parameter words {words:?}")));
                }
                if let Some(expected) = freed {
                    if node.classes.destroyed != expected {
                        problems.push(context(format!(
                            "destroyed {:x?}, the original {:x?}",
                            node.classes.destroyed, expected
                        )));
                    }
                }
                if let Some((_, expected)) = list {
                    if nested[..expected.len().min(nested.len())] != expected[..] {
                        problems.push(context(format!(
                            "channel list {nested:x?}, the original {expected:x?}"
                        )));
                    }
                }
                {
                    let fixture = fixture.borrow();
                    if fixture.events != expected_events {
                        let at = fixture
                            .events
                            .iter()
                            .zip(&expected_events)
                            .position(|(ours, theirs)| ours != theirs)
                            .unwrap_or(fixture.events.len().min(expected_events.len()));
                        problems.push(context(format!(
                            "event {at} of {} (the original {}):\n    got  {:?}\n    want {:?}",
                            fixture.events.len(),
                            expected_events.len(),
                            fixture.events.get(at),
                            expected_events.get(at)
                        )));
                    }
                    events_compared += expected_events.len();
                }
                let client = word(&request, 0);
                for state in states {
                    states_compared += 1;
                    let parts: Vec<&str> = state.split(' ').collect();
                    let handle = u32::from_str_radix(parts[1], 16).unwrap_or(0);
                    let ours = match parts[0] {
                        "tsg" => node.classes.channels.group(client, handle).map(|group| {
                            format!(
                                "tsg {handle:x} {:x} {:x} {:x} 0 {:x} {:x} {:x} {:x}",
                                group.id,
                                group.runlist,
                                node.classes.channels.member_count(client, handle),
                                group.timeslice_us,
                                u8::from(group.legacy),
                                u8::from(group.runlist_assigned),
                                group.unique_id
                            )
                        }),
                        "chan" => node
                            .classes
                            .channels
                            .channel(client, handle)
                            .map(|channel| {
                                format!(
                                    "chan {handle:x} {:x} {:x} {:x} {:x} {:x} {:x} {:x} {:x}",
                                    channel.id,
                                    channel.runlist,
                                    channel.veid,
                                    channel.cid,
                                    u8::from(channel.context_bound),
                                    channel.instance.address,
                                    channel.userd,
                                    if fields[0] == "A"
                                        && word(&request, 12) == 0xc36f
                                        && params.len() >= 0x88
                                    {
                                        word(&params, 0x84)
                                    } else {
                                        0
                                    }
                                )
                            }),
                        _ => {
                            let base = number(parts[2]);
                            let length = if parts[1] == "inst" { 0x1000 } else { 0x200 };
                            Some(format!(
                                "image {} {base:x} {}",
                                parts[1],
                                fixture.borrow().sparse(base, length)
                            ))
                        }
                    };
                    if ours.as_deref() != Some(state) {
                        let shown = |text: &str| -> String { text.chars().take(160).collect() };
                        problems.push(context(format!(
                            "state\n    got  {}\n    want {}",
                            shown(ours.as_deref().unwrap_or("-")),
                            shown(state)
                        )));
                    }
                }
            }
            other => panic!("unknown record {other} at line {index}"),
        }
    }
    if !problems.is_empty() {
        let skip: usize = std::env::var("NV_RS_ORACLE_SKIP")
            .ok()
            .and_then(|text| text.parse().ok())
            .unwrap_or(0);
        let take: usize = std::env::var("NV_RS_ORACLE_TAKE")
            .ok()
            .and_then(|text| text.parse().ok())
            .unwrap_or(25);
        for problem in problems.iter().skip(skip).take(take) {
            std::println!("{problem}");
        }
        panic!("{} requests differ from the original", problems.len());
    }
    std::println!(
        "rmapi channel oracle: {} allocations, {} frees, {} controls, {events_compared} events \
         and {states_compared} state lines compared; nothing skipped, no mask",
        counts.get("A").copied().unwrap_or(0),
        counts.get("F").copied().unwrap_or(0),
        counts.get("C").copied().unwrap_or(0)
    );
    assert!(counts.get("A").copied().unwrap_or(0) >= 250);
}
