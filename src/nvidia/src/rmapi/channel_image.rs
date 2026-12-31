//! The values a channel puts into GPU-visible memory, as ordered write lists: the
//! page-directory words of the instance block, the RAMFC, runlist entries, and the
//! notification record. Pure functions; `rmapi::channel` hands the lists to its provider.
//!
//! Evidence: every list here is compared store by store with the executed original
//! (`rmapi::channel_oracle_tests`, record `target/rmapi/original-rmapi-channel.txt`): the
//! base words, the subcontext table of a subcontext-mode and of a legacy-mode channel, the
//! RAMFC slot sequence of `_nv028300rm` (values from `fifo::initialize_ramfc`), the USERD
//! words and the notification record. Runlist entries are `fifo::single_channel_runlist`
//! (the 16-byte formats of fifo.md 3.4); no schedule is in the record yet.
use crate::fifo::{self, RamfcParameters, RunlistChannel};
use crate::gpu::legacy_hal::chip::ChipId;
use crate::gpu::legacy_hal::mmu_v1::{self, PdeAperture};
use crate::mmu::ramin::Aperture;
use crate::rmapi::channel::{ContextBuffer, Instance, PageDir, MAX_SUBCONTEXTS};
use crate::rmapi::status;
use nv_rs_abi::NvStatus;

/// Bytes `_nv028300rm` zeroes before the RAMFC slots (`_nv027933rm`).
pub const RAMFC_BYTES: u32 = 0x200;
/// Bytes `fifo::initialize_ramfc` works on (it also holds the words at 0x218..0x227).
pub const RAMFC_IMAGE_BYTES: usize = 0x228;

pub const RAMIN_PAGE_DIR_BASE_LO: u32 = 0x200;
pub const RAMIN_PAGE_DIR_BASE_HI: u32 = 0x204;
pub const RAMIN_ADR_LIMIT_LO: u32 = 0x208;
pub const RAMIN_ADR_LIMIT_HI: u32 = 0x20c;
pub const RAMIN_SC_PDB_VALID: u32 = 0x298;
/// `NV_RAMIN_SC_PAGE_DIR_BASE_*(i)`: word 168 + 4 i.
pub const RAMIN_SC_PAGE_DIR_BASE: u32 = 0x2a0;
/// RAMFC word that holds the VEID in bits 5:0 beyond the zeroed range.
pub const RAMFC_VEID_WORD: u32 = 0x218;
/// The timeslice of the channel: timeout in bits 7:0, scale in 15:12, enable in bit 28.
pub const RAMFC_TIMESLICE_WORD: u32 = 0xf8;

const PDB_TARGET_SYS_COHERENT: u32 = 2;
const PDB_VOLATILE: u32 = 1 << 2;
const PDB_FAULT_REPLAY_TEX: u32 = 1 << 4;
const PDB_FAULT_REPLAY_GCC: u32 = 1 << 5;
const PDB_VER2: u32 = 1 << 10;
const PDB_BIG_PAGE_64K: u32 = 1 << 11;
/// An invalid subcontext entry: target INVALID in the low word, and the high word the
/// trace shows beside it.
const SC_INVALID: (u32, u32) = (1, 1);

/// One step of an instance-block image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op<'a> {
    /// 32-bit stores `(byte offset, value)`, in this order.
    Write(&'a [(u32, u32)]),
    /// One 64-bit store.
    Write64 { offset: u32, value: u64 },
    /// The flush `kgmmuInstBlkInit_IMPL` ends with (`kbusFlush`).
    Flush,
    /// Read the word, clear the bits of `clear`, set those of `set`, store it.
    Modify { offset: u32, clear: u32, set: u32 },
}

/// The two words that name a page directory (`NV_RAMIN_PAGE_DIR_BASE_*` and the
/// per-subcontext copies, which share the layout).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PdbWords {
    pub lo: u32,
    pub hi: u32,
}

impl PdbWords {
    /// `kgmmuInstBlkPageDirBaseGet_GV100`: version-2 page tables with 64 KiB big pages;
    /// the fault-replay bits when the space takes replayable faults. A directory in
    /// system memory is taken as coherent and volatile (the original derives both from
    /// the descriptor; only the video memory case was observed).
    pub fn new(directory: &PageDir, fault_replay: bool) -> Self {
        let mut lo = (directory.address as u32 & !0xfff) | PDB_VER2 | PDB_BIG_PAGE_64K;
        if directory.sysmem {
            lo |= PDB_TARGET_SYS_COHERENT | PDB_VOLATILE;
        }
        if fault_replay {
            lo |= PDB_FAULT_REPLAY_TEX | PDB_FAULT_REPLAY_GCC;
        }
        Self {
            lo,
            hi: (directory.address >> 32) as u32,
        }
    }

    /// `gmmuInstBlkInitPdb_GM10X` (`_nv040835rm`) / `gmmuInstBlkInitPdb_GM20X` (`_nv040836rm`)
    /// and `_nv040839rm` (40-bit VA limit at `+0x208`): delegates encoding to
    /// [`mmu_v1::encode_inst_pdb`], setting bit 11 (`PDB_BIG_PAGE_64K`) only on Maxwell Gen2
    /// (`GM20x`) when `big_page_64k` is true, with no `PDB_VER2` or fault-replay bits. Rejects
    /// physical PDB addresses `>= 1 << 40` or misaligned to 4 KiB rather than silently truncating.
    pub fn new_v1(
        chip: ChipId,
        directory: &PageDir,
        big_page_64k: bool,
        va_limit: u64,
    ) -> Result<(Self, u64), NvStatus> {
        if directory.address >= (1u64 << 40) {
            return Err(status::INVALID_ADDRESS);
        }
        if directory.address & 0xfff != 0 {
            return Err(status::INVALID_ARGUMENT);
        }
        let aperture = if directory.sysmem {
            PdeAperture::SysMemCoh
        } else {
            PdeAperture::VideoMemory
        };
        let encoded = mmu_v1::encode_inst_pdb(
            chip,
            directory.address,
            aperture,
            directory.sysmem,
            big_page_64k,
            0,
            va_limit,
        );
        Ok((
            Self {
                lo: encoded.word_200,
                hi: encoded.word_204,
            },
            encoded.va_limit_208,
        ))
    }
}

/// The base words in the original's order (`kgmmuInstBlkInit_IMPL`): the address limit
/// (`(vaLimit & mask) | 0xfff`) as one 64-bit store at 0x208, then the directory, high
/// word first.
pub fn directory_words(
    base: PdbWords,
    limit: u64,
    sink: &mut dyn FnMut(Op) -> NvStatus,
) -> NvStatus {
    let result = sink(Op::Write64 {
        offset: RAMIN_ADR_LIMIT_LO,
        value: limit | 0xfff,
    });
    if result != status::OK {
        return result;
    }
    let result = sink(Op::Write(&[
        (RAMIN_PAGE_DIR_BASE_HI, base.hi),
        (RAMIN_PAGE_DIR_BASE_LO, base.lo),
    ]));
    if result != status::OK {
        return result;
    }
    sink(Op::Flush)
}

/// The directory words of the zombie-subcontext dummy page (`kfifoGetDummyPageMemDesc`):
/// video memory, version-2 format, 64 KiB big pages, no fault replay.
pub fn dummy_words(address: u64) -> PdbWords {
    PdbWords {
        lo: (address as u32 & !0xfff) | PDB_VER2 | PDB_BIG_PAGE_64K,
        hi: (address >> 32) as u32,
    }
}

/// The subcontext table: each of the 64 entries in turn, high word then low word (the
/// directory of a valid subcontext, 1 / 1 for an invalid one), each followed by a flush
/// (one `kgmmuInstBlkInit` per subcontext); then the valid mask, low word then high word. `space_of` gives the directory words of a valid subcontext.
pub fn subcontext_words(
    space_of: &mut dyn FnMut(u32) -> Result<Option<PdbWords>, NvStatus>,
    sink: &mut dyn FnMut(Op) -> NvStatus,
) -> NvStatus {
    let mut valid = 0u64;
    for veid in 0..MAX_SUBCONTEXTS {
        let (lo, hi) = match space_of(veid) {
            Ok(Some(words)) => {
                valid |= 1 << veid;
                (words.lo, words.hi)
            }
            Ok(None) => SC_INVALID,
            Err(status) => return status,
        };
        let offset = RAMIN_SC_PAGE_DIR_BASE + 16 * veid;
        let result = sink(Op::Write(&[(offset + 4, hi), (offset, lo)]));
        if result != status::OK {
            return result;
        }
        let result = sink(Op::Flush);
        if result != status::OK {
            return result;
        }
    }
    sink(Op::Write(&[
        (RAMIN_SC_PDB_VALID, valid as u32),
        (RAMIN_SC_PDB_VALID + 4, (valid >> 32) as u32),
    ]))
}

fn get(memory: &[u8], offset: u32) -> u32 {
    crate::le::idx::u32(memory, offset as usize)
}

fn emit_ramfc_words(
    mut word_at: impl FnMut(u32) -> u32,
    parameters: &RamfcParameters,
    sink: &mut dyn FnMut(Op) -> NvStatus,
) -> NvStatus {
    let mut word = |offset: u32| (offset, word_at(offset));
    let config = if parameters.flag_3f9 { 0x100 } else { 0 };
    // GP_BASE, GP_BASE_HI, GP_PUT, GP_GET; SIGNATURE; PB_HEADER; SUBDEVICE; ACQUIRE; the
    // timeslice word; the channel id; HCE_CTRL; the VEID.
    let result = sink(Op::Write(&[
        word(0x48),
        word(0x4c),
        word(0x00),
        word(0x14),
        word(0x10),
        word(0x84),
        word(0x94),
        word(0x30),
        word(0xf8),
        word(0xe8),
        word(0xe4),
        word(0xfc),
    ]));
    if result != status::OK {
        return result;
    }
    let result = sink(Op::Modify {
        offset: RAMFC_VEID_WORD,
        clear: 0x3f,
        set: u32::from(parameters.veid),
    });
    if result != status::OK {
        return result;
    }
    // CONFIG in its three steps around the fault method buffer, then TARGET.
    let result = sink(Op::Write(&[(0xf4, config)]));
    if result != status::OK {
        return result;
    }
    if parameters.method_buffer.is_some() {
        let result = sink(Op::Write(&[word(0x220), word(0x224)]));
        if result != status::OK {
            return result;
        }
    }
    sink(Op::Write(&[
        (0xf4, config | 0x1000),
        word(0xf4),
        word(0xac),
    ]))
}

/// The RAMFC slot sequence of `_nv028300rm` for the image `fifo::initialize_ramfc` built
/// in `memory` from `parameters`. The word at 0x218 lies beyond the zeroed range, so its
/// VEID field is a read-modify-write, as in the original.
pub fn ramfc_words(
    memory: &[u8; RAMFC_IMAGE_BYTES],
    parameters: &RamfcParameters,
    sink: &mut dyn FnMut(Op) -> NvStatus,
) -> NvStatus {
    emit_ramfc_words(|offset| get(memory, offset), parameters, sink)
}

/// The RAMFC slot sequence of `_nv028300rm` computed directly from `parameters` via
/// `fifo::ramfc_words`, avoiding a 552-byte stack buffer in `rmapi::channel::ramfc`.
pub fn ramfc_from_parameters(
    parameters: &RamfcParameters,
    sink: &mut dyn FnMut(Op) -> NvStatus,
) -> NvStatus {
    let Ok(words) = fifo::ramfc_words(*parameters) else {
        return status::INVALID_ARGUMENT;
    };
    emit_ramfc_words(|offset| words.word(offset), parameters, sink)
}

/// Pre-Volta RAMFC variant for architectures with legacy 8-byte runlists:
/// - [`PreVoltaRamfc::Maxwell`] (`GM107`–`GM206`, `0xb06f`): stock `_nv027966rm` is a no-op, so
///   RAMFC `+0xf4` is not written even when `flag_3f9` / `privileged` is set.
/// - [`PreVoltaRamfc::Pascal`] (`GP100`–`GP108`, `0xc06f`): stock `_nv027965rm` writes
///   `+0xf4 = 0x100` when `flag_3f9` / `privileged` is set (else `0`), without Volta's `0x1000`
///   PBENTRY trap bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreVoltaRamfc {
    Maxwell,
    Pascal,
}

/// Pre-Volta (Maxwell `0xb06f` & Pascal `0xc06f`) RAMFC slot image matching stock 580.178.04:
/// `0x30 = fifo::acquire_word(*parameters)` (`0x7fff_f902` when timeout is disabled),
/// Pascal-only `0xf4 = 0x100` when `flag_3f9` / privileged else `0` (omitted on Maxwell per
/// `_nv027966rm`) — never setting Volta's `0x1000` bit, which arms Pascal's PBDMA `PBENTRY`
/// trap — leaving `0xac`/`0xb8`/`0xfc` at `0` and omitting Volta-only `0x218` (VEID) and
/// `0x220`/`0x224` (fault method buffer). Returns `(slots, len)` where `len` is `10` on Maxwell
/// and `11` on Pascal.
pub fn ramfc_pre_volta_slots(
    parameters: &RamfcParameters,
    layout: PreVoltaRamfc,
) -> Result<([(u32, u32); 11], usize), NvStatus> {
    if parameters.channel_id >= 4096
        || parameters.default_device >= 32
        || !parameters.gpfifo_entries.is_power_of_two()
    {
        return Err(status::INVALID_ARGUMENT);
    }
    let mask = if parameters.device_mask == 0 {
        1u32 << parameters.default_device
    } else {
        parameters.device_mask
    };
    let gp_base_hi = ((parameters.gpfifo_va >> 32) as u32 & 0xff)
        | (parameters.gpfifo_entries.trailing_zeros() << 16);
    let slots = [
        (0x10, 0xface),
        (0x30, crate::fifo::acquire_word(*parameters)),
        (0x48, parameters.gpfifo_va as u32),
        (0x4c, gp_base_hi),
        (0x84, 0x2040_0000),
        (0x94, 0x3000_0000 | (mask & 0xfff)),
        (0x9c, 0x100),
        (0xe4, if parameters.privileged { 0x20 } else { 0 }),
        (0xe8, u32::from(parameters.channel_id)),
        (0xf8, 0x1000_3080),
        (0xf4, if parameters.flag_3f9 { 0x100 } else { 0 }),
    ];
    let len = match layout {
        PreVoltaRamfc::Maxwell => 10,
        PreVoltaRamfc::Pascal => 11,
    };
    Ok((slots, len))
}

/// Emits [`ramfc_pre_volta_slots`] through `sink` for a pre-Volta (`0xb06f`/`0xc06f`) channel.
pub fn ramfc_words_pre_volta(
    parameters: &RamfcParameters,
    layout: PreVoltaRamfc,
    sink: &mut dyn FnMut(Op) -> NvStatus,
) -> NvStatus {
    match ramfc_pre_volta_slots(parameters, layout) {
        Ok((slots, len)) => sink(Op::Write(&slots[..len])),
        Err(err) => err,
    }
}

/// TSG header of a runlist: type, timeslice, number of channel entries, group id.
pub fn runlist_header(timeout: u8, scale: u8, length: u32, group: u32) -> [u32; 4] {
    [
        1 | u32::from(scale & 0xf) << 16 | u32::from(timeout) << 24,
        length,
        group,
        0,
    ]
}

/// Channel entry of a runlist (`fifo::single_channel_runlist`, words 4..8) with explicit USERD aperture.
pub fn runlist_entry_with_aperture(
    userd: u64,
    userd_aperture: Aperture,
    instance: Instance,
    channel: u32,
    runqueue: u8,
) -> Option<[u32; 4]> {
    let words = fifo::single_channel_runlist(RunlistChannel {
        tsg: 0,
        channel: u16::try_from(channel).ok()?,
        runqueue,
        instance_address: instance.address,
        instance_aperture: instance.aperture,
        userd_address: userd,
        userd_aperture,
        timeslice_scale: 0,
        timeslice_timeout: 0,
    })
    .ok()?;
    Some([words[4], words[5], words[6], words[7]])
}

/// Channel entry of a runlist (`fifo::single_channel_runlist`, words 4..8). USERD is in
/// the client's video memory.
pub fn runlist_entry(
    userd: u64,
    instance: Instance,
    channel: u32,
    runqueue: u8,
) -> Option<[u32; 4]> {
    runlist_entry_with_aperture(userd, Aperture::Video, instance, channel, runqueue)
}

/// The stores that fill one `NvNotification` at `base`, in the order
/// `kchannelUpdateNotifierMem_IMPL` makes them: info16, info32, the two timestamp words,
/// status. Each item is (offset, value, bytes).
pub fn notification(
    base: u64,
    time: [u32; 2],
    info32: u32,
    info16: u16,
    status: u16,
) -> [(u64, u32, usize); 5] {
    [
        (base + 12, u32::from(info16), 2),
        (base + 8, info32, 4),
        (base, time[0], 4),
        (base + 4, time[1], 4),
        (base + 14, u32::from(status), 2),
    ]
}

/// The sum of 0x20801218: each buffer rounded up to its alignment, plus one alignment
/// whenever the alignment differs from the previous buffer's (starting from 0).
pub fn context_buffer_total(buffers: &[ContextBuffer]) -> u64 {
    let mut total = 0u64;
    let mut previous = 0u64;
    for buffer in buffers {
        if previous != buffer.alignment {
            total = total.wrapping_add(buffer.alignment);
            previous = buffer.alignment;
        }
        total = total.wrapping_add(if buffer.alignment != 0 {
            buffer.size.div_ceil(buffer.alignment) * buffer.alignment
        } else {
            buffer.size
        });
    }
    total
}

#[cfg(test)]
mod mmu_v1_tests {
    use super::*;

    #[test]
    fn pdb_words_v1_delegates_to_legacy_hal_for_gm10x_and_gm20x() {
        let dir = PageDir {
            address: 0x34_5678_9000,
            entries: 0,
            sysmem: false,
        };
        let (gm107, limit_107) =
            PdbWords::new_v1(ChipId::Gm107, &dir, true, 0x0001_ffff_ffff_ffff).unwrap();
        assert_eq!(gm107.lo, 0x5678_9000);
        assert_eq!(gm107.hi, 0x34);
        assert_eq!(limit_107, 0x00ff_ffff_ffff);

        let dir_sys = PageDir {
            address: 0x34_5678_9000,
            entries: 0,
            sysmem: true,
        };
        let (gm200_64k, limit_200) =
            PdbWords::new_v1(ChipId::Gm200, &dir_sys, true, 0x00ff_1234_5000).unwrap();
        assert_eq!(
            gm200_64k.lo,
            0x5678_9000 | PDB_BIG_PAGE_64K | PDB_TARGET_SYS_COHERENT | PDB_VOLATILE
        );
        assert_eq!(gm200_64k.hi, 0x34);
        assert_eq!(limit_200, 0x00ff_1234_5fff);

        let (gm200_128k, _) =
            PdbWords::new_v1(ChipId::Gm200, &dir_sys, false, 0x00ff_ffff_ffff).unwrap();
        assert_eq!(
            gm200_128k.lo,
            0x5678_9000 | PDB_TARGET_SYS_COHERENT | PDB_VOLATILE
        );
    }

    #[test]
    fn pdb_words_v1_rejects_above_40_bit_and_unaligned() {
        let too_high = PageDir {
            address: 1u64 << 40,
            entries: 0,
            sysmem: false,
        };
        assert_eq!(
            PdbWords::new_v1(ChipId::Gm107, &too_high, false, 0x00ff_ffff_ffff),
            Err(status::INVALID_ADDRESS)
        );
        let unaligned = PageDir {
            address: 0x34_5678_9001,
            entries: 0,
            sysmem: false,
        };
        assert_eq!(
            PdbWords::new_v1(ChipId::Gm107, &unaligned, false, 0x00ff_ffff_ffff),
            Err(status::INVALID_ARGUMENT)
        );
    }
}
