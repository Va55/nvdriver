//! GP100 and GV100 InfoROM reader: the flash file system behind the PROM window.
//!
//! On the Tesla P100 PCIe 16 GB the InfoROM objects are not stored as flat objects, as
//! the `inforom_spi` scanner expects, but in a small block file system that NVIDIA's
//! driver reads through the PROM window (`NV_PROM_DATA`, BAR0 `0x300000`). The layout
//! below is what a kernel mmiotrace of NVIDIA's driver and the bytes it read show on
//! two such cards: the driver reads the 16-byte header of every block, then the
//! payloads of the blocks it needs. Nothing here writes a register.
//!
//! - The area starts with a 128-byte block holding the magic `"JFFS"`, the dword 2
//!   and the area size in bytes (0x8000 on both cards).
//! - Every further 128-byte block is a 16-byte header plus up to 112 payload bytes:
//!   - byte 0: state. 0xff is free; bit 1 set and bit 0 clear means the block is
//!     current (0x02, 0x06, 0x0e seen); 0x04 and 0x00 are superseded blocks.
//!   - bytes 1..4: the object tag (`IMG`, `OBD`, `ECC`, ...);
//!   - bytes 4..6: the offset of the payload in the object (little endian);
//!   - byte 6: the payload length; byte 7: a sequence number (a newer copy of
//!     the same chunk has a higher one, modulo 256);
//!   - byte 8: a checksum. The 128 bytes of a current block sum to 0 modulo 256, but
//!     with state bit 3 set the checksum may be stale and stock does not check it;
//!   - bytes 9..16: zero. Stock's mount skips a block where one is not, or where state
//!     bit 0 is set (`_nv013778rm`), so an older copy counts instead.
//! - Joining the current chunks of a tag gives the object as open-gpu-kernel-modules
//!   `ifrstruct.h` describes it (`INFOROM_IMG_OBJECT_V1_00`,
//!   `INFOROM_OBD_OBJECT_V1_XX`), starting with the 8-byte object header (tag,
//!   version, subversion, size). The object checksum byte is not kept up to date in
//!   this format; the block checksums replace it.
//!
//! NVIDIA's driver toggles bit 0 of BAR0 `0xe208` around its reads, which moves the
//! window by 0xa00 bytes; the content is the same, so this reader uses the default
//! view and touches no register. The area sits at a different window offset on each
//! of the two cards, so the reader looks for the magic instead of a fixed offset
//! (stock divergence SD-104).
//!
//! GV100 boards hold the same file system in an area of 0xb000 bytes, again at an offset that
//! varies. Window offsets seen: 0x40600 (a Tesla V100 SXM2 32 GB in a stock trace, a Quadro
//! GV100), 0x3f600 (five Quadro GV100) and 0x3e600 (two Tesla V100 PCIe 16 GB).

/// BAR0 offset of the PROM window (`NV_PROM_DATA`).
pub const PROM_BASE: u64 = 0x30_0000;
/// Size of the PROM window.
const PROM_WINDOW: u32 = 0x10_0000;
/// File system block size.
const BLOCK: u32 = 0x80;
/// Block header size.
const BLOCK_HEADER: u32 = 16;
/// `"JFFS"` read as a little-endian dword.
const MAGIC: u32 =
    b'J' as u32 | ((b'F' as u32) << 8) | ((b'F' as u32) << 16) | ((b'S' as u32) << 24);
/// Largest area accepted (both P100s use 0x8000).
const MAX_AREA: u32 = 0x1_0000;
/// Object headers kept for `GET_INFOROM_OBJECT_VERSION`.
pub const MAX_OBJECTS: usize = 16;
/// `INFOROM_IMG_OBJECT_V1_00_PACKED_SIZE`.
pub const IMG_SIZE: usize = 64;
/// `INFOROM_OBD_OBJECT_V1_XX_PACKED_SIZE`.
pub const OBD_SIZE: usize = 128;
/// Most chunks one object may have (OBD has two on the P100).
const MAX_CHUNKS: usize = 8;

/// Version of one object, from its 8-byte object header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectVersion {
    pub tag: [u8; 3],
    pub version: u8,
    pub subversion: u8,
}

/// What the GP100 InfoROM gives `nvidia-smi`: the IMG and OBD objects and the
/// header versions of every object. `PartialEq` is written out so that comparing two
/// (inside `GpuFacts`) never becomes a `memcmp`/`bcmp` call in the kernel object.
#[derive(Clone, Copy, Debug, Eq)]
pub struct Gp100InfoRom {
    /// The file system was found.
    pub found: bool,
    /// PROM-window offset and size of the area (0 when not found).
    pub area: u32,
    pub area_size: u32,
    /// `INFOROM_IMG_OBJECT_V1_00`; meaningful only when `img_valid`.
    pub img: [u8; IMG_SIZE],
    /// The IMG object was complete, with a matching header.
    pub img_valid: bool,
    /// `INFOROM_OBD_OBJECT_V1_XX`; meaningful only when `obd_valid`.
    pub obd: [u8; OBD_SIZE],
    /// The OBD object was complete, with a matching header.
    pub obd_valid: bool,
    /// The `EEN` (ECC enable, id 0xf) object was complete: all 112 bytes (`3s2bwb26d`), with the right size and tag, any
    /// version, as stock `_nv037353rm` asks. With overlapping blocks stock can decide otherwise (stock divergence SD-113).
    pub een_valid: bool,
    /// `EEN` asks for ECC on (`_nv037098rm` over its 26 dwords); `None` after a failed read of `EEN`.
    pub een_on: Option<bool>,
    /// What `0x208f1105` answers, from `checksums`: `Some(true)` the files pass stock's check, `Some(false)` one does
    /// not, `None` unknown (stock divergence SD-207).
    pub checksums_ok: Option<bool>,
    pub versions: [ObjectVersion; MAX_OBJECTS],
    pub version_count: u8,
}

impl Gp100InfoRom {
    pub const EMPTY: Self = Self {
        found: false,
        area: 0,
        area_size: 0,
        img: [0; IMG_SIZE],
        img_valid: false,
        obd: [0; OBD_SIZE],
        obd_valid: false,
        een_valid: false,
        een_on: Some(false),
        checksums_ok: None,
        versions: [ObjectVersion {
            tag: [0; 3],
            version: 0,
            subversion: 0,
        }; MAX_OBJECTS],
        version_count: 0,
    };

    /// The IMG object, if it was read intact.
    pub fn img(&self) -> Option<&[u8; IMG_SIZE]> {
        self.img_valid.then_some(&self.img)
    }

    /// The OBD object, if it was read intact.
    pub fn obd(&self) -> Option<&[u8; OBD_SIZE]> {
        self.obd_valid.then_some(&self.obd)
    }

    /// The header version of the object `tag`, if the InfoROM holds it.
    pub fn object_version(&self, tag: &[u8; 3]) -> Option<(u8, u8)> {
        let count = usize::from(self.version_count).min(MAX_OBJECTS);
        let mut i = 0;
        while i < count {
            let v = &self.versions[i];
            if v.tag[0] == tag[0] && v.tag[1] == tag[1] && v.tag[2] == tag[2] {
                return Some((v.version, v.subversion));
            }
            i += 1;
        }
        None
    }

    /// Writes the IMG version string (15 characters, as nvidia-smi prints it as "Image
    /// Version") into `out`, NUL terminated.
    /// Returns false (and leaves `out` zero) without an intact IMG object.
    pub fn image_version_into(&self, out: &mut [u8; 16]) -> bool {
        zero(out);
        let Some(img) = self.img() else {
            return false;
        };
        let mut i = 0;
        while i < 15 {
            out[i] = core::hint::black_box(img[8 + i]);
            i += 1;
        }
        out[0] != 0
    }

    /// Clears every field in place, without a bulk copy.
    #[inline(never)]
    pub fn clear(&mut self) {
        self.found = false;
        self.area = 0;
        self.area_size = 0;
        zero(&mut self.img);
        self.img_valid = false;
        zero(&mut self.obd);
        self.obd_valid = false;
        self.een_valid = false;
        self.een_on = Some(false);
        self.checksums_ok = None;
        for v in self.versions.iter_mut() {
            v.tag = [core::hint::black_box(0); 3];
            v.version = 0;
            v.subversion = 0;
        }
        self.version_count = 0;
    }
}

// Byte-wise equality without a `memcmp`/`bcmp` library call.
use crate::le::idx::eq as same_bytes;

impl PartialEq for Gp100InfoRom {
    fn eq(&self, other: &Self) -> bool {
        self.found == other.found
            && self.area == other.area
            && self.area_size == other.area_size
            && self.img_valid == other.img_valid
            && self.obd_valid == other.obd_valid
            && self.een_valid == other.een_valid
            && self.een_on == other.een_on
            && self.checksums_ok == other.checksums_ok
            && self.version_count == other.version_count
            && self
                .versions
                .iter()
                .zip(other.versions.iter())
                .all(|(a, b)| {
                    same_bytes(&a.tag, &b.tag)
                        && core::hint::black_box(a.version) == b.version
                        && a.subversion == b.subversion
                })
            && same_bytes(&self.img, &other.img)
            && same_bytes(&self.obd, &other.obd)
    }
}

impl Default for Gp100InfoRom {
    fn default() -> Self {
        Self::EMPTY
    }
}

use crate::gpu::rom_bit::prom_read32_checked;
use crate::gpu::vbios_devinit::parse_inforom_sen_with_checksum;
use crate::le::idx::{copy, put_u32, zero};

/// A block header, as read.
#[derive(Clone, Copy)]
struct Header {
    words: [u32; 2],
    state: u8,
    tag: [u8; 3],
    offset: u16,
    len: u8,
    seq: u8,
}

impl Header {
    fn from_words(w0: u32, w1: u32) -> Self {
        Self {
            words: [w0, w1],
            state: w0 as u8,
            tag: [(w0 >> 8) as u8, (w0 >> 16) as u8, (w0 >> 24) as u8],
            offset: w1 as u16,
            len: (w1 >> 16) as u8,
            seq: (w1 >> 24) as u8,
        }
    }

    fn current(&self) -> bool {
        self.state & 0x03 == 0x02
    }
}

/// One chunk picked for an object: where it sits in the object and in the area.
#[derive(Clone, Copy)]
struct Chunk {
    offset: u16,
    len: u8,
    seq: u8,
    block: u32,
    /// The first two dwords of its header, as read when the block was picked.
    words: [u32; 2],
}

/// `new` is newer than `old` (sequence numbers wrap at 256).
fn newer(new: u8, old: u8) -> bool {
    (new.wrapping_sub(old) as i8) > 0
}

/// `rd32` returns `None` for a read that failed. Every value it returns is flash content.
struct Prom<F: FnMut(u64) -> Option<u32>> {
    rd32: F,
    /// The block that `read_block` read last.
    block: [u8; BLOCK as usize],
}

impl<F: FnMut(u64) -> Option<u32>> Prom<F> {
    fn new(rd32: F) -> Self {
        Self {
            rd32,
            block: [0; BLOCK as usize],
        }
    }

    /// One dword of the PROM window; `None` when the read failed.
    fn word(&mut self, off: u32) -> Option<u32> {
        if off >= PROM_WINDOW {
            return None;
        }
        let rd32 = &mut self.rd32;
        prom_read32_checked(
            &mut |at| rd32(u64::from(at)).ok_or(()),
            PROM_BASE as u32 + off,
        )
    }

    fn header(&mut self, block: u32) -> Option<Header> {
        Some(Header::from_words(self.word(block)?, self.word(block + 4)?))
    }

    /// Reads a block into `self.block`, except for the header words the caller picked it by. Returns
    /// whether the block counts: header bytes 9..16 are zero (`_nv013778rm`), and its 128 bytes, those
    /// `payload` returns included, sum to 0 modulo 256 or state bit 3 exempts it from the checksum
    /// (`_nv013819rm`).
    fn read_block(&mut self, block: u32, words: [u32; 2]) -> Option<bool> {
        put_u32(&mut self.block, 0, words[0]);
        put_u32(&mut self.block, 4, words[1]);
        let mut at = 8;
        while at < BLOCK {
            let word = self.word(block + at)?;
            put_u32(&mut self.block, at as usize, word);
            at += 4;
        }
        let sum = self.block.iter().fold(0u8, |sum, &b| sum.wrapping_add(b));
        let reserved_is_zero = self.block[9..16].iter().all(|&b| b == 0);
        Some(reserved_is_zero && (words[0] & 0x08 != 0 || sum == 0))
    }

    /// The payload area of the block that `read_block` read last.
    fn payload(&self) -> &[u8] {
        &self.block[BLOCK_HEADER as usize..]
    }

    /// Validates one area header starting from an already-read first dword (after caller-checked
    /// `expected_size` bounds). Shared by `find_area_status` and `validate_area`.
    fn area_header_from_first(
        &mut self,
        base: u32,
        w0: u32,
        expected_size: Option<u32>,
    ) -> AreaHeader {
        if w0 != MAGIC {
            return AreaHeader::NotMagic;
        }
        let Some(ver) = self.word(base + 4) else {
            return AreaHeader::ReadError;
        };
        if ver != 2 {
            return AreaHeader::Malformed;
        }
        let Some(size) = self.word(base + 8) else {
            return AreaHeader::ReadError;
        };
        if !area_bounds_valid(base, size) || expected_size.is_some_and(|expected| expected != size)
        {
            return AreaHeader::Malformed;
        }
        AreaHeader::Valid(size)
    }

    /// Looks for the area header on a block boundary, distinguishing a clean scan of a live
    /// `0x55 0xaa` PCI ROM window with zero read errors and zero `"JFFS"` magic words
    /// (`NotPresent`) from a read failure, unmapped PROM, or malformed `"JFFS"` candidate
    /// (`Failed`). Stops immediately on any failed PROM read.
    fn find_area_status(&mut self) -> AreaLookup {
        use crate::gpu::inforom_spi::has_pci_rom_signature;
        let Some(first_w0) = self.word(0) else {
            return AreaLookup::Failed;
        };
        let mut saw_magic = false;
        let mut off = 0u32;
        while off + BLOCK <= PROM_WINDOW {
            let w0 = if off == 0 {
                first_w0
            } else {
                let Some(v) = self.word(off) else {
                    return AreaLookup::Failed;
                };
                v
            };
            match self.area_header_from_first(off, w0, None) {
                AreaHeader::Valid(size) => return AreaLookup::Found(off, size),
                AreaHeader::NotMagic => {}
                AreaHeader::Malformed => saw_magic = true,
                AreaHeader::ReadError => return AreaLookup::Failed,
            }
            off += BLOCK;
        }
        if !saw_magic
            && has_pci_rom_signature(first_w0)
            && self.word(0).is_some_and(has_pci_rom_signature)
        {
            AreaLookup::NotPresent
        } else {
            AreaLookup::Failed
        }
    }

    /// Looks for the area header on a block boundary.
    fn find_area(&mut self) -> Option<(u32, u32)> {
        match self.find_area_status() {
            AreaLookup::Found(off, size) => Some((off, size)),
            AreaLookup::NotPresent | AreaLookup::Failed => None,
        }
    }

    /// Validates a caller located area without scanning the PROM window.
    fn validate_area(&mut self, base: u32, expected_size: u32) -> Option<(u32, u32)> {
        if !area_bounds_valid(base, expected_size) {
            return None;
        }
        let w0 = self.word(base)?;
        match self.area_header_from_first(base, w0, Some(expected_size)) {
            AreaHeader::Valid(_) => Some((base, expected_size)),
            AreaHeader::NotMagic | AreaHeader::Malformed | AreaHeader::ReadError => None,
        }
    }
}

/// Classification of one candidate JFFS area superblock header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AreaHeader {
    Valid(u32),
    NotMagic,
    Malformed,
    ReadError,
}

/// Outcome of scanning the PROM window for a JFFS block-FS area header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AreaLookup {
    Found(u32, u32),
    NotPresent,
    Failed,
}

/// Outcome of reading a JFFS block-FS `PBL` object while distinguishing a clean `PBL`
/// (`FoundClean`), an older fallback recovery after skipping a corrupt current `PBL` block
/// (`FoundFallback`), a clean live PCI ROM window with no `"JFFS"` area (`NotPresent`), a clean
/// `"JFFS"` area whose intact `ROM` directory does not list `"PBL"` and which contains zero
/// current `"PBL"` blocks (`AbsentInArea`), and a read failure or unreadable/corrupt JFFS area
/// (`Failed`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockFsPblRead {
    FoundClean(usize),
    FoundFallback(usize),
    NotPresent,
    AbsentInArea,
    Failed,
}

/// The shared geometry rule for scanned and caller-located areas.
fn area_bounds_valid(base: u32, size: u32) -> bool {
    base.is_multiple_of(BLOCK)
        && size.is_multiple_of(BLOCK)
        && (2 * BLOCK..=MAX_AREA).contains(&size)
        && base.checked_add(size).is_some_and(|end| end <= PROM_WINDOW)
}

/// Picks the newest current chunk per offset for `tag`, keeping only blocks that
/// `read_block` accepts. `None` on a read error.
fn pick_chunks<F: FnMut(u64) -> Option<u32>>(
    prom: &mut Prom<F>,
    base: u32,
    size: u32,
    tag: &[u8; 3],
    out: &mut [Option<Chunk>; MAX_CHUNKS],
) -> Option<()> {
    pick_chunks_in_range(prom, base, size, tag, 0, u16::MAX, out)
}

/// [`pick_chunks`] for the offsets from `min_offset` up to, not including, `max_offset`. Two blocks at
/// one offset are compared in every object, and overlapping ones at different offsets are both kept
/// (stock divergence SD-104).
fn pick_chunks_in_range<F: FnMut(u64) -> Option<u32>>(
    prom: &mut Prom<F>,
    base: u32,
    size: u32,
    tag: &[u8; 3],
    min_offset: u16,
    max_offset: u16,
    out: &mut [Option<Chunk>; MAX_CHUNKS],
) -> Option<()> {
    let mut block = base + BLOCK;
    while block < base + size {
        let h = prom.header(block)?;
        if h.current()
            && h.tag[0] == tag[0]
            && h.tag[1] == tag[1]
            && h.tag[2] == tag[2]
            && h.offset >= min_offset
            && h.offset < max_offset
            && u32::from(h.len) <= BLOCK - BLOCK_HEADER
        {
            let chunk = Chunk {
                offset: h.offset,
                len: h.len,
                seq: h.seq,
                block,
                words: h.words,
            };
            let slot = out
                .iter()
                .position(|c| matches!(c, Some(c) if c.offset == h.offset))
                .or_else(|| out.iter().position(Option::is_none));
            if let Some(slot) = slot {
                let replace = match out[slot] {
                    Some(old) => newer(h.seq, old.seq),
                    None => true,
                };
                if replace && prom.read_block(block, h.words)? {
                    out[slot] = Some(chunk);
                }
            }
        }
        block += BLOCK;
    }
    Some(())
}

/// Joins the chunks of `tag` into `buf`. The object must fill `buf` exactly, with
/// no gap, and its header must name `tag` with the size `buf.len()`.
fn assemble<F: FnMut(u64) -> Option<u32>>(
    prom: &mut Prom<F>,
    base: u32,
    size: u32,
    tag: &[u8; 3],
    buf: &mut [u8],
) -> Option<bool> {
    let mut chunks = [None; MAX_CHUNKS];
    pick_chunks(prom, base, size, tag, &mut chunks)?;
    if buf.len() < 8 || buf.len() > 128 {
        return Some(false);
    }
    // One bit per object byte: [0] for bytes 0..64, [1] for 64..128.
    let mut covered = [0u64; 2];
    for chunk in chunks.iter().flatten() {
        let start = usize::from(chunk.offset);
        let end = start + usize::from(chunk.len);
        if end > buf.len() || !prom.read_block(chunk.block, chunk.words)? {
            return Some(false);
        }
        copy(&mut buf[start..end], prom.payload());
        for at in start..end {
            covered[at / 64] |= 1u64 << (at % 64);
        }
    }
    let mut at = 0;
    while at < buf.len() {
        if covered[at / 64] & (1u64 << (at % 64)) == 0 {
            return Some(false);
        }
        at += 1;
    }
    let size_ok = usize::from(crate::le::idx::u16(buf, 5)) == buf.len();
    Some(size_ok && buf[0] == tag[0] && buf[1] == tag[1] && buf[2] == tag[2])
}

/// Records the object header of every tag that has a current, intact chunk at
/// offset 0 (the newest one when there are several).
fn collect_versions<F: FnMut(u64) -> Option<u32>>(
    prom: &mut Prom<F>,
    base: u32,
    size: u32,
    out: &mut Gp100InfoRom,
) -> Option<()> {
    let mut seqs = [0u8; MAX_OBJECTS];
    let mut block = base + BLOCK;
    while block < base + size {
        let h = prom.header(block)?;
        if h.current() && h.offset == 0 && h.len >= 5 && u32::from(h.len) <= BLOCK - BLOCK_HEADER {
            let count = usize::from(out.version_count);
            let known = out.versions[..count]
                .iter()
                .position(|v| v.tag[0] == h.tag[0] && v.tag[1] == h.tag[1] && v.tag[2] == h.tag[2]);
            let slot = match known {
                Some(i) if newer(h.seq, seqs[i]) => Some(i),
                Some(_) => None,
                None if count < MAX_OBJECTS => Some(count),
                None => None,
            };
            if let Some(i) = slot {
                if prom.read_block(block, h.words)? && same_bytes(&prom.payload()[..3], &h.tag) {
                    out.versions[i] = ObjectVersion {
                        tag: h.tag,
                        version: prom.payload()[3],
                        subversion: prom.payload()[4],
                    };
                    seqs[i] = h.seq;
                    if i == count {
                        out.version_count += 1;
                    }
                }
            }
        }
        block += BLOCK;
    }
    Some(())
}

/// Picks the newest current chunk of `tag` that covers byte offset `pos` and that `read_block`
/// accepts. Of blocks at different offsets stock takes the first in flash (stock divergence SD-104).
/// Returns `None` on PROM read failure, `Some(None)` if no such chunk covers `pos`.
/// When `skipped_corrupt` is `Some`, sets it to `true` if any current `tag` block had an invalid
/// payload length or failed `read_block` during selection (preserving fallback provenance even if
/// a later validation read succeeds).
fn pick_chunk_covering<F: FnMut(u64) -> Option<u32>>(
    prom: &mut Prom<F>,
    base: u32,
    size: u32,
    tag: &[u8; 3],
    pos: u16,
    mut skipped_corrupt: Option<&mut bool>,
    mut io_error: Option<&mut bool>,
) -> Option<Option<Chunk>> {
    let mut best: Option<Chunk> = None;
    let mut block = base + BLOCK;
    while block < base + size {
        let Some(h) = prom.header(block) else {
            if let Some(flag) = io_error.as_deref_mut() {
                *flag = true;
            }
            return None;
        };
        if h.current() && h.tag[0] == tag[0] && h.tag[1] == tag[1] && h.tag[2] == tag[2] {
            if h.len == 0 || u32::from(h.len) > BLOCK - BLOCK_HEADER {
                if let Some(flag) = skipped_corrupt.as_deref_mut() {
                    *flag = true;
                }
            } else if h.offset <= pos && pos < h.offset.saturating_add(u16::from(h.len)) {
                let replace = match best {
                    Some(old) => newer(h.seq, old.seq),
                    None => true,
                };
                if replace {
                    let Some(ok) = prom.read_block(block, h.words) else {
                        if let Some(flag) = io_error.as_deref_mut() {
                            *flag = true;
                        }
                        return None;
                    };
                    if ok {
                        best = Some(Chunk {
                            offset: h.offset,
                            len: h.len,
                            seq: h.seq,
                            block,
                            words: h.words,
                        });
                    } else if let Some(flag) = skipped_corrupt.as_deref_mut() {
                        *flag = true;
                    }
                }
            }
        }
        block += BLOCK;
    }
    Some(best)
}

/// Reassembles one object (`tag`) inside an already-located JFFS area (`base`, `size`) into `buf`.
fn read_object_in_area<F: FnMut(u64) -> Option<u32>>(
    prom: &mut Prom<F>,
    base: u32,
    size: u32,
    tag: &[u8; 3],
    buf: &mut [u8],
    mut skipped_corrupt: Option<&mut bool>,
    mut io_error: Option<&mut bool>,
) -> Option<usize> {
    let mut fill_up_to = |buf: &mut [u8], pos: &mut usize, limit: usize| -> Option<()> {
        while *pos < limit {
            let chunk = pick_chunk_covering(
                prom,
                base,
                size,
                tag,
                *pos as u16,
                skipped_corrupt.as_deref_mut(),
                io_error.as_deref_mut(),
            )??;
            let start = usize::from(chunk.offset);
            let end = start.saturating_add(usize::from(chunk.len));
            if end <= *pos || end > buf.len() {
                return None;
            }
            match prom.read_block(chunk.block, chunk.words) {
                Some(true) => {}
                Some(false) => return None,
                None => {
                    if let Some(flag) = io_error.as_deref_mut() {
                        *flag = true;
                    }
                    return None;
                }
            }
            copy(&mut buf[*pos..end], &prom.payload()[*pos - start..]);
            *pos = end;
        }
        Some(())
    };
    let mut pos = 0usize;
    fill_up_to(buf, &mut pos, 8)?;
    // A size of 0 is refused here, as in stock's version lookup (`_nv037095rm`). The upper limit is
    // that of `buf`; stock's is 32,768 (stock divergence SD-104). A wrong tag or any other wrong size
    // is for the parser, which gives it another status.
    let obj_len = usize::from(crate::le::idx::u16(buf, 5));
    if obj_len == 0 || obj_len > buf.len() {
        return None;
    }
    fill_up_to(buf, &mut pos, obj_len)?;
    // Block-FS protects every 128-byte block with its own checksum (`prom.read_block`;
    // not with state bit 3) and does not maintain the inner InfoROM object checksum byte,
    // so callers must skip `inforom_verify_checksum`.
    Some(obj_len)
}

/// Reads a GP100/GP104/GV100 JFFS block-FS InfoROM object (`tag`, e.g. `b"PBL"` or `b"ECC"`)
/// into caller-supplied scratch `buf`. Reassembles iteratively by byte offset so any valid chunk
/// length (`1..=112` bytes) is supported without fixed-size chunk arrays. Returns `Some(obj_size)`
/// when a complete object was reassembled.
#[inline(never)]
pub fn read_object_into(
    rd32: impl FnMut(u64) -> Option<u32>,
    tag: &[u8; 3],
    buf: &mut [u8],
) -> Option<usize> {
    let mut prom = Prom::new(rd32);
    let (base, size) = prom.find_area()?;
    read_object_in_area(&mut prom, base, size, tag, buf, None, None)
}

/// Reads one object from a caller-located and validated JFFS area without scanning the PROM
/// window for another area.
pub fn read_object_at_into(
    rd32: impl FnMut(u64) -> Option<u32>,
    area: u32,
    size: u32,
    tag: &[u8; 3],
    buf: &mut [u8],
) -> Option<usize> {
    let mut prom = Prom::new(rd32);
    let (base, size) = prom.validate_area(area, size)?;
    read_object_in_area(&mut prom, base, size, tag, buf, None, None)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PblBlocksAudit {
    Intact,
    Corrupt,
    IoError,
}

/// Verifies that every current block in `(base, size)` passes `prom.read_block` (so a newer
/// current `PBL` block whose tag byte was corrupted with checksum enabled cannot hide behind an
/// older intact copy) and that every current `PBL`-tagged block has valid payload length,
/// skipping obsolete `!h.current()` blocks. Distinguishes a PROM transport read failure
/// (`IoError`) from a corrupt current block (`Corrupt`).
fn pbl_current_blocks_intact<F: FnMut(u64) -> Option<u32>>(
    prom: &mut Prom<F>,
    base: u32,
    size: u32,
) -> PblBlocksAudit {
    let mut block = base + BLOCK;
    while block < base + size {
        let Some(h) = prom.header(block) else {
            return PblBlocksAudit::IoError;
        };
        if h.current() {
            if same_bytes(&h.tag, b"PBL") && (h.len == 0 || u32::from(h.len) > BLOCK - BLOCK_HEADER)
            {
                return PblBlocksAudit::Corrupt;
            }
            match prom.read_block(block, h.words) {
                Some(true) => {}
                Some(false) => return PblBlocksAudit::Corrupt,
                None => return PblBlocksAudit::IoError,
            }
        }
        block += BLOCK;
    }
    PblBlocksAudit::Intact
}

/// Confirms that a JFFS area cleanly omits a `PBL` object:
/// 1) every current block in `(base, size)` passes `prom.read_block` with zero I/O errors,
/// 2) zero current blocks carry tag `b"PBL"`,
/// 3) no two current `b"ROM"` blocks overlap in offset and length (and all stay within `0..112`),
///    so sequence-based reassembly cannot shadow an earlier `ROM` copy that lists `PBL`,
/// 4) the `b"ROM"` directory object reassembles intact with contiguous coverage of `0..rom_len`
///    at size `0x40` (10 entries) or `0x70` (19 entries) with matching header tag and declared
///    length, and
/// 5) none of the directory entries lists `b"PBL"`.
#[inline(never)]
fn jffs_area_confirmed_without_pbl<F: FnMut(u64) -> Option<u32>>(
    prom: &mut Prom<F>,
    base: u32,
    size: u32,
) -> bool {
    if pbl_current_blocks_intact(prom, base, size) != PblBlocksAudit::Intact {
        return false;
    }
    let mut rom_seen_bytes: u128 = 0;
    let mut block = base + BLOCK;
    while block < base + size {
        let Some(h) = prom.header(block) else {
            return false;
        };
        if h.current() {
            if same_bytes(&h.tag, b"PBL") {
                return false;
            }
            if same_bytes(&h.tag, b"ROM") {
                let len = usize::from(h.len);
                let off = usize::from(h.offset);
                if len == 0 || off.checked_add(len).is_none_or(|end| end > 112) {
                    return false;
                }
                let mask = ((1u128 << len) - 1) << off;
                if (rom_seen_bytes & mask) != 0 {
                    return false;
                }
                rom_seen_bytes |= mask;
            }
        }
        block += BLOCK;
    }
    let mut rom_buf = [0u8; 112];
    let mut rom_skipped_corrupt = false;
    let Some(rom_len) = read_object_in_area(
        prom,
        base,
        size,
        b"ROM",
        &mut rom_buf,
        Some(&mut rom_skipped_corrupt),
        None,
    ) else {
        return false;
    };
    if rom_skipped_corrupt
        || !matches!(rom_len, 0x40 | 0x70)
        || rom_seen_bytes != (1u128 << rom_len) - 1
        || !same_bytes(&rom_buf[0..3], b"ROM")
        || usize::from(crate::le::idx::u16(&rom_buf, 5)) != rom_len
    {
        return false;
    }
    let entries = if rom_len == 0x40 { 10 } else { 19 };
    let mut i = 0;
    while i < entries {
        let off = 14 + i * 5;
        if same_bytes(&rom_buf[off..off + 3], b"PBL") {
            return false;
        }
        i += 1;
    }
    true
}

/// Reads the GP100/GV100 block-FS InfoROM `PBL` object into caller-supplied scratch `buf`
/// (up to 1536 bytes, covering v2.01 336B, v2.00 1040B, and v3.00 1292B, #1683), distinguishing
/// a clean `PBL` (`FoundClean`), a fallback recovery after skipping a corrupt current `PBL` block
/// (`FoundFallback`), a clean live PCI ROM window containing no `"JFFS"` area (`NotPresent`), a
/// clean `"JFFS"` area whose intact `ROM` directory omits `"PBL"` with zero current `"PBL"`
/// blocks (`AbsentInArea`), and a read failure, unmapped PROM, or unreadable/corrupt JFFS area
/// (`Failed`).
#[inline(never)]
pub fn read_pbl_checked_presence(
    rd32: impl FnMut(u64) -> Option<u32>,
    buf: &mut [u8; 1536],
) -> BlockFsPblRead {
    let mut prom = Prom::new(rd32);
    match prom.find_area_status() {
        AreaLookup::NotPresent => BlockFsPblRead::NotPresent,
        AreaLookup::Failed => BlockFsPblRead::Failed,
        AreaLookup::Found(base, size) => {
            let mut skipped_corrupt = false;
            let mut io_error = false;
            match read_object_in_area(
                &mut prom,
                base,
                size,
                b"PBL",
                buf,
                Some(&mut skipped_corrupt),
                Some(&mut io_error),
            ) {
                Some(len) => match pbl_current_blocks_intact(&mut prom, base, size) {
                    PblBlocksAudit::Intact if !skipped_corrupt => BlockFsPblRead::FoundClean(len),
                    // Preserve the already-reconstructed PBL for VRAM page retirement even when
                    // a different/older current block fails checksum or transport audit, while
                    // reporting FoundFallback so PMU I2C carve eligibility remains fail-closed.
                    PblBlocksAudit::Intact | PblBlocksAudit::Corrupt | PblBlocksAudit::IoError => {
                        BlockFsPblRead::FoundFallback(len)
                    }
                },
                None if !skipped_corrupt
                    && !io_error
                    && jffs_area_confirmed_without_pbl(&mut prom, base, size) =>
                {
                    BlockFsPblRead::AbsentInArea
                }
                None => BlockFsPblRead::Failed,
            }
        }
    }
}

/// Reads the GP100/GV100 block-FS InfoROM `PBL` object into caller-supplied scratch `buf`
/// (up to 1536 bytes, covering v2.01 336B, v2.00 1040B, and v3.00 1292B, #1683).
#[inline(never)]
pub fn read_pbl_into(rd32: impl FnMut(u64) -> Option<u32>, buf: &mut [u8; 1536]) -> Option<usize> {
    read_object_into(rd32, b"PBL", buf)
}

/// Reads the GP100 InfoROM through the PROM window into `out` (cleared first).
/// `rd32` reads one BAR0 dword at an absolute BAR0 offset. Returns whether the
/// file system was found; `out` then holds what could be read intact. A read
/// that fails (`None`) stops the read at once: no further dword is read, `out` is left
/// cleared and the result is false. Only in the last steps a failed read keeps the rest: in
/// `EEN` it leaves `een_valid` false, in the checksum walk after it `checksums_ok` unknown.
pub fn read_into(rd32: impl FnMut(u64) -> Option<u32>, out: &mut Gp100InfoRom) -> bool {
    out.clear();
    let mut prom = Prom::new(rd32);
    if read_area(&mut prom, out).is_none() {
        out.clear();
        return false;
    }
    true
}

/// Reads a caller-located GP100/GV100 InfoROM area after checking its JFFS header.
/// The supplied offset and size are PROM-window relative. No other area is scanned.
pub fn read_at_into(
    rd32: impl FnMut(u64) -> Option<u32>,
    area: u32,
    size: u32,
    out: &mut Gp100InfoRom,
) -> bool {
    out.clear();
    let mut prom = Prom::new(rd32);
    let read = prom
        .validate_area(area, size)
        .and_then(|(base, size)| read_objects(&mut prom, base, size, out));
    if read.is_none() {
        out.clear();
        return false;
    }
    true
}

/// [`read_into`] without the final clear: `None` when the area is not found or a
/// read before the last step fails. `Some(false)` from `assemble` is a complete but invalid object, and
/// the read goes on after it.
fn read_area<F: FnMut(u64) -> Option<u32>>(
    prom: &mut Prom<F>,
    out: &mut Gp100InfoRom,
) -> Option<()> {
    let (base, size) = prom.find_area()?;
    read_objects(prom, base, size, out)
}

/// Reads the objects of an area whose header the caller has validated. The header is not read again.
fn read_objects<F: FnMut(u64) -> Option<u32>>(
    prom: &mut Prom<F>,
    base: u32,
    size: u32,
    out: &mut Gp100InfoRom,
) -> Option<()> {
    out.found = true;
    out.area = base;
    out.area_size = size;
    out.img_valid = assemble(prom, base, size, b"IMG", &mut out.img)? && out.img[3] == 1;
    if !out.img_valid {
        zero(&mut out.img);
    }
    out.obd_valid = assemble(prom, base, size, b"OBD", &mut out.obd)? && out.obd[3] == 1;
    if !out.obd_valid {
        zero(&mut out.obd);
    }
    collect_versions(prom, base, size, out)?;
    let mut een = [0; 112];
    let valid = assemble(prom, base, size, b"EEN", &mut een);
    let een = parse_inforom_sen_with_checksum(&een, false);
    out.een_valid = valid == Some(true);
    out.een_on = valid.map(|valid| valid && een.is_ok_and(|een| een.parity_enabled));
    // Not after a failed read of `EEN`, which ends the read.
    if valid.is_some() {
        // A second pass must agree before the InfoROM is called damaged: one bad PROM sample is not damage.
        out.checksums_ok = checksums(prom, base, size)
            .filter(|&ok| ok || checksums(prom, base, size) == Some(false));
    }
    Some(())
}

/// Most files stock's mount takes (`_nv013778rm`).
const MAX_FILES: usize = 20;
/// Payload bytes of a block: a file's chunks start at multiples of this.
const CHUNK: usize = (BLOCK - BLOCK_HEADER) as usize;

/// What [`checksums`] keeps of one file.
#[derive(Clone, Copy)]
struct File {
    tag: [u8; 3],
    /// One bit for each chunk index seen: 128 chunks, 14 KB (the largest file seen, a V100 `ECC`, has 93).
    chunks: [u64; 2],
    /// The sum of the chunk lengths (stock's file size), the furthest byte covered, the size in the object header.
    len: u32,
    end: u32,
    declared: u32,
    bad_sum: bool,
}

/// Stock's `_nv013769rm` over its mount (`_nv013795rm`, `_nv013760rm`): every file that the `ROM` object lists exists,
/// and every file's blocks have good checksums, join without a gap and fill the size in the object header. The object
/// checksum byte is not looked at. `None` where that cannot be said: a failed read, a `ROM` object that is not intact
/// (stock's mount then fails), or a layout this walk does not decide: two current blocks at one offset, a tag of zeros,
/// a block without data or with an odd offset, over [`MAX_FILES`] files, or a file under 8 bytes.
#[inline(never)]
fn checksums<F: FnMut(u64) -> Option<u32>>(
    prom: &mut Prom<F>,
    base: u32,
    size: u32,
) -> Option<bool> {
    let mut files = [File {
        tag: [0; 3],
        chunks: [0; 2],
        len: 0,
        end: 0,
        declared: 0,
        bad_sum: false,
    }; MAX_FILES];
    let mut count = 0;
    let mut rom = [0u8; CHUNK];
    let mut block = base + BLOCK;
    while block < base + size {
        let h = prom.header(block)?;
        let at = block;
        block += BLOCK;
        if !h.current() {
            continue;
        }
        // False for a wrong sum without state bit 3, and for a byte in 9..16.
        let passes = prom.read_block(at, h.words)?;
        // A block with such a byte is not part of any file (`_nv013778rm`).
        if prom.block[9..16].iter().any(|&b| b != 0) {
            continue;
        }
        let (offset, len) = (usize::from(h.offset), usize::from(h.len));
        let index = offset / CHUNK;
        if h.tag == [0; 3] || len == 0 || len > CHUNK || offset % CHUNK != 0 || index >= 128 {
            return None;
        }
        let mut i = 0;
        while i < count && !same_bytes(&files[i].tag, &h.tag) {
            i += 1;
        }
        let file = files.get_mut(i)?;
        if i == count {
            count += 1;
            file.tag = h.tag;
        }
        let bit = 1 << (index % 64);
        if file.chunks[index / 64] & bit != 0 {
            return None;
        }
        file.chunks[index / 64] |= bit;
        file.len += len as u32;
        file.end = file.end.max((offset + len) as u32);
        file.bad_sum |= !passes;
        if offset == 0 && len >= 8 {
            file.declared = u32::from(crate::le::idx::u16(prom.payload(), 5));
        }
        if offset == 0 && same_bytes(&h.tag, b"ROM") {
            copy(&mut rom[..len], &prom.payload()[..len]);
        }
    }
    let files = files.get(..count)?;
    let intact = |f: &File| !f.bad_sum && f.end == f.len && f.declared == f.len;
    let listed = |tag: &[u8]| files.iter().find(|f| same_bytes(&f.tag, tag));
    let directory = listed(b"ROM")?;
    // `_nv013760rm`: the directory is 64 or 112 bytes, with a 5-byte entry from byte 14 on.
    let entries = match directory.len {
        0x40 => 10,
        0x70 => 19,
        _ => return None,
    };
    if !intact(directory) {
        return None;
    }
    // Stock fails the control for a file too short for an object header.
    if files.iter().any(|f| f.len < 8) {
        return None;
    }
    let mut sound = files.iter().all(intact);
    for i in 0..entries {
        let tag = &rom[14 + i * 5..17 + i * 5];
        let unused = tag.iter().all(|&b| b == 0) || tag.iter().all(|&b| b == 0xff);
        sound &= unused || listed(tag).is_some();
    }
    Some(sound)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::registers::RegisterIo;
    use nv_rs_abi::NvStatus;
    use std::vec::Vec;

    struct ReadOnlyImage<'a> {
        bytes: &'a [u8],
        writes: usize,
    }

    impl RegisterIo for ReadOnlyImage<'_> {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            let at = offset.checked_sub(PROM_BASE as u32).ok_or(NvStatus(0x25))? as usize;
            let bytes = self.bytes.get(at..at + 4).ok_or(NvStatus(0x25))?;
            Ok(crate::le::u32(bytes, 0))
        }

        fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
            self.writes += 1;
            Err(NvStatus(0x56))
        }
    }

    /// A synthetic PROM window with an area at `base` (no real card data).
    struct Image {
        bytes: Vec<u8>,
        base: usize,
        next: usize,
    }

    impl Image {
        fn new(base: usize) -> Self {
            let mut bytes = std::vec![0xffu8; PROM_WINDOW as usize];
            bytes[base..base + 4].copy_from_slice(b"JFFS");
            bytes[base + 4..base + 8].copy_from_slice(&2u32.to_le_bytes());
            bytes[base + 8..base + 12].copy_from_slice(&0x8000u32.to_le_bytes());
            bytes[base + 12..base + 128].fill(0);
            Self {
                bytes,
                base,
                next: 1,
            }
        }

        /// Writes one block; returns its PROM offset.
        fn block(
            &mut self,
            state: u8,
            tag: &[u8; 3],
            offset: u16,
            seq: u8,
            payload: &[u8],
        ) -> usize {
            let at = self.base + self.next * 0x80;
            self.next += 1;
            let b = &mut self.bytes[at..at + 0x80];
            b.fill(0);
            b[0] = state | 0x02;
            b[1..4].copy_from_slice(tag);
            b[4..6].copy_from_slice(&offset.to_le_bytes());
            b[6] = payload.len() as u8;
            b[7] = seq;
            b[16..16 + payload.len()].copy_from_slice(payload);
            let sum = b.iter().fold(0u8, |a, &x| a.wrapping_add(x));
            b[8] = 0u8.wrapping_sub(sum);
            // A superseded block has bit 1 cleared after the checksum was written.
            b[0] = state;
            at
        }

        fn dword(&self, addr: u64) -> Option<u32> {
            Some(crate::le::u32(&self.bytes, (addr - PROM_BASE) as usize))
        }

        fn read(&self) -> Gp100InfoRom {
            let mut out = Gp100InfoRom::EMPTY;
            let bytes = &self.bytes;
            read_into(
                |addr| {
                    let at = (addr - PROM_BASE) as usize;
                    Some(u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()))
                },
                &mut out,
            );
            out
        }

        fn read_at(&self, base: usize, size: u32) -> Gp100InfoRom {
            let mut out = Gp100InfoRom::EMPTY;
            let mut io = ReadOnlyImage {
                bytes: &self.bytes,
                writes: 0,
            };
            read_at_into(
                |addr| io.read32(addr as u32).ok(),
                base as u32,
                size,
                &mut out,
            );
            assert_eq!(io.writes, 0);
            out
        }
    }

    fn object(tag: &[u8; 3], version: u8, sub: u8, size: usize) -> Vec<u8> {
        let mut o = std::vec![0u8; size];
        o[..3].copy_from_slice(tag);
        o[3] = version;
        o[4] = sub;
        o[5..7].copy_from_slice(&(size as u16).to_le_bytes());
        o
    }

    fn obd() -> Vec<u8> {
        let mut o = object(b"OBD", 1, 1, 128);
        o[12..19].copy_from_slice(b"Product");
        o[36..41].copy_from_slice(b"SN123");
        o[79..86].copy_from_slice(b"900-TST");
        o
    }

    fn img() -> Vec<u8> {
        let mut o = object(b"IMG", 1, 0, 64);
        o[8..23].copy_from_slice(b"T000.0000.00.01");
        o
    }

    /// The layout seen on the P100: static IMG/OBD blocks, versions from headers.
    fn standard(base: usize) -> Image {
        let mut im = Image::new(base);
        let (o, i) = (obd(), img());
        im.block(0x02, b"IMG", 0, 0, &i);
        im.block(0x02, b"OBD", 0, 0, &o[..0x70]);
        im.block(0x02, b"OBD", 0x70, 0, &o[0x70..]);
        im.block(0x00, b"\0\0\0", 0, 0, &[]);
        im.block(0x06, b"ECC", 0, 0x3f, &object(b"ECC", 4, 1, 0x70)[..0x70]);
        im.block(0x0e, b"EEN", 0, 3, &object(b"EEN", 1, 0, 0x70)[..0x70]);
        im
    }

    #[test]
    fn reads_img_obd_and_versions_from_blocks() {
        let ir = standard(0x2_0000).read();
        assert!(ir.found);
        assert_eq!((ir.area, ir.area_size), (0x2_0000, 0x8000));
        let mut version = [0u8; 16];
        assert!(ir.image_version_into(&mut version));
        assert_eq!(&version, b"T000.0000.00.01\0");
        let obd = ir.obd().unwrap();
        assert_eq!(&obd[79..86], b"900-TST");
        assert_eq!(&obd[36..41], b"SN123");
        assert_eq!(ir.object_version(b"OBD"), Some((1, 1)));
        assert_eq!(ir.object_version(b"ECC"), Some((4, 1)));
        assert_eq!(ir.object_version(b"EEN"), Some((1, 0)));
        assert_eq!(ir.object_version(b"IMG"), Some((1, 0)));
        assert_eq!(ir.object_version(b"PWR"), None);
    }

    #[test]
    fn reads_a_located_area_and_rejects_bad_headers_without_scanning() {
        let im = standard(0x3_9600);
        let ir = im.read_at(0x3_9600, 0x8000);
        assert!(ir.found);
        assert_eq!((ir.area, ir.area_size), (0x3_9600, 0x8000));
        assert_eq!(ir.object_version(b"ECC"), Some((4, 1)));
        let mut image_version = [0; 16];
        assert!(ir.image_version_into(&mut image_version));
        assert_eq!(&image_version, b"T000.0000.00.01\0");
        assert_eq!(&ir.obd().unwrap()[79..86], b"900-TST");
        let mut ecc = [0u8; 4096];
        let ecc_len = read_object_at_into(
            |addr| {
                let at = (addr - PROM_BASE) as usize;
                im.bytes
                    .get(at..at + 4)
                    .map(|bytes| crate::le::u32(bytes, 0))
            },
            0x3_9600,
            0x8000,
            b"ECC",
            &mut ecc,
        );
        assert!(ecc_len.is_some());

        let mut bad_magic = standard(0x3_9600);
        bad_magic.bytes[0x3_9600] = 0;
        assert!(!bad_magic.read_at(0x3_9600, 0x8000).found);

        let wrong_size = standard(0x3_9600).read_at(0x3_9600, 0x4000);
        assert!(!wrong_size.found);

        let truncated = standard(0x3_9600);
        let mut out = Gp100InfoRom::EMPTY;
        let end = 0x3_9600 + 0x7f84;
        assert!(!read_at_into(
            |addr| {
                let at = (addr - PROM_BASE) as usize;
                truncated
                    .bytes
                    .get(at..at + 4)
                    .filter(|_| at + 4 <= end)
                    .map(|bytes| crate::le::u32(bytes, 0))
            },
            0x3_9600,
            0x8000,
            &mut out,
        ));
        assert_eq!(out, Gp100InfoRom::EMPTY);
    }

    /// A scan uses the header that it validated: a second sample of it, which could fail alone, is
    /// not a condition for the board data.
    #[test]
    fn a_scan_does_not_need_a_second_header_read() {
        const AREA: usize = 0x2_0000;
        let im = standard(AREA);
        let expected = im.read();
        assert!(expected.obd().is_some());
        for word in [0, 4, 8] {
            for second in [None, Some(0xbadf_5040)] {
                let header = PROM_BASE + AREA as u64 + word;
                let mut samples = 0;
                let mut out = Gp100InfoRom::EMPTY;
                let found = read_into(
                    |addr| {
                        samples += u32::from(addr == header);
                        if addr == header && samples > 1 {
                            second
                        } else {
                            im.dword(addr)
                        }
                    },
                    &mut out,
                );
                assert!(found, "header word {word}, second sample {second:x?}");
                assert_eq!(out, expected);
            }
        }
    }

    /// An InfoROM with a `ROM` directory, `OBD` in two blocks, and `ECC` and `EEN` as stock updates them in place
    /// (state bit 2, `EEN` exempt from the block checksum by bit 3). Returns the blocks of ROM, OBD, OBD, ECC, EEN.
    fn listed() -> (Image, [usize; 5]) {
        let mut rom = object(b"ROM", 1, 0, 0x40);
        for (i, tag) in [b"IMG", b"OBD", b"ECC", b"EEN"].into_iter().enumerate() {
            rom[14 + i * 5..17 + i * 5].copy_from_slice(tag);
        }
        let (mut im, o) = (Image::new(0x2_0000), obd());
        let at = [
            im.block(0x02, b"ROM", 0, 0, &rom),
            im.block(0x02, b"OBD", 0, 0, &o[..0x70]),
            im.block(0x02, b"OBD", 0x70, 0, &o[0x70..]),
            im.block(0x06, b"ECC", 0, 0, &object(b"ECC", 4, 1, 0x70)),
            im.block(0x0e, b"EEN", 0, 0, &object(b"EEN", 1, 0, 0x70)),
        ];
        im.block(0x02, b"IMG", 0, 0, &img());
        (im, at)
    }

    enum Damage {
        No,
        /// Flips a bit of this byte of a block; with `true` the block checksum follows.
        Flip(usize, usize, bool),
        Gone(usize),
        /// A further current block: state, tag, length.
        Add(u8, &'static [u8; 3], usize),
    }

    /// The expected answers are stock 580.178.04's on these very images, run offline: `_nv022589rm` gives 2 for
    /// `Some(true)` and 3 for `Some(false)`. `None` where stock has no file system (its mount fails on a `ROM` object
    /// that is damaged or gone) or gives status 0x1f (a file of 4 bytes), and for two current blocks at one place,
    /// where stock answers 3 (`OBD`) or 2 (`ECC`).
    #[test]
    fn checksums_answer_as_stock_on_the_same_images() {
        use Damage::{Add, Flip, Gone, No};
        for (case, damage, want) in [
            (0, No, Some(true)),
            (1, Flip(2, 20, false), Some(false)), // data of `OBD`
            (2, Flip(3, 40, false), Some(false)), // data of `ECC`
            (3, Flip(2, 20, true), Some(true)),   // the same data change with the block sum right
            (4, Flip(4, 40, false), Some(true)),  // exempt block
            (5, Flip(1, 21, true), Some(false)),  // size word of `OBD`
            (6, Flip(3, 21, true), Some(false)),  // size word of `ECC`
            (7, Flip(2, 12, false), Some(false)), // reserved header byte
            (8, Gone(1), Some(false)),
            (9, Gone(2), Some(false)),
            (10, Gone(3), Some(false)),
            (11, Flip(0, 40, false), None),
            (12, Gone(0), None),
            (13, Add(0x02, b"OBD", 0x70), None),
            (14, Add(0x06, b"ECC", 0x70), None),
            (15, Add(0x02, b"PWR", 4), None),
        ] {
            let (mut im, at) = listed();
            match damage {
                No => {}
                Flip(block, byte, resum) => {
                    let at = at[block];
                    im.bytes[at + byte] ^= 1;
                    let sum = |a: u8, &b: &u8| a.wrapping_add(b);
                    if resum {
                        let sum = im.bytes[at..at + 0x80].iter().fold(0, sum);
                        im.bytes[at + 8] = im.bytes[at + 8].wrapping_sub(sum);
                    }
                }
                Gone(block) => im.bytes[at[block]..at[block] + 0x80].fill(0xff),
                Add(state, tag, len) => {
                    im.block(state, tag, 0, 1, &object(tag, 1, 0, 0x70)[..len]);
                }
            }
            let ir = im.read();
            assert!(ir.found && ir.checksums_ok == want, "case {case}");
        }
    }

    /// One wrong read is not damage, since the second walk must agree; a failed one leaves the answer unknown and
    /// the rest of the InfoROM in place.
    #[test]
    fn one_bad_sample_or_a_failed_read_is_not_damage() {
        let (im, at) = listed();
        // The last read of this word is the one of the checksum walk.
        let word = PROM_BASE + at[2] as u64 + 0x40;
        let (mut total, mut out) = (0, Gp100InfoRom::EMPTY);
        let count = |addr| {
            total += u32::from(addr == word);
            im.dword(addr)
        };
        assert!(read_into(count, &mut out) && out.checksums_ok == Some(true));
        for failed in [false, true] {
            let mut seen = 0;
            let bad = |addr| {
                seen += u32::from(addr == word);
                let last = addr == word && seen == total;
                im.dword(addr)
                    .filter(|_| !(last && failed))
                    .map(|w| w ^ u32::from(last))
            };
            assert!(read_into(bad, &mut out) && out.een_valid, "{failed}");
            assert!(
                out.obd().is_some() && out.checksums_ok.is_none(),
                "{failed}"
            );
        }
    }

    #[test]
    fn finds_the_area_wherever_it_sits() {
        assert!(standard(0x5_1080).read().obd().is_some());
        let mut none = Image::new(0x1000);
        none.bytes[0x1000..0x1004].copy_from_slice(b"JFFX");
        assert!(!none.read().found);
    }

    /// The V100 area: 0xb000 bytes, at the window offsets seen on GV100 boards.
    #[test]
    fn reads_the_v100_area_up_to_its_last_block() {
        for base in [0x3_e600, 0x3_f600, 0x4_0600] {
            let mut im = standard(base);
            im.bytes[base + 8..base + 12].copy_from_slice(&0xb000u32.to_le_bytes());
            im.next = 0xb000 / 0x80 - 1;
            im.block(0x06, b"PBL", 0, 1, &object(b"PBL", 3, 0, 0x70));
            let ir = im.read();
            assert_eq!((ir.area, ir.area_size), (base as u32, 0xb000));
            assert!(ir.img().is_some() && ir.obd().is_some());
            assert_eq!(ir.object_version(b"PBL"), Some((3, 0)));
        }
    }

    #[test]
    fn superseded_and_corrupt_blocks_are_ignored_newest_copy_wins() {
        let mut im = standard(0x2_0000);
        // An older ECC copy marked superseded, and a newer one with a broken checksum.
        im.block(0x04, b"ECC", 0, 0x40, &object(b"ECC", 9, 9, 0x70)[..0x70]);
        let bad = im.block(0x06, b"ECC", 0, 0x41, &object(b"ECC", 8, 8, 0x70)[..0x70]);
        im.bytes[bad + 40] ^= 1;
        assert_eq!(im.read().object_version(b"ECC"), Some((4, 1)));
        // A newer intact copy wins, also across the 255 -> 0 wrap.
        let mut wrap = Image::new(0x2_0000);
        wrap.block(0x06, b"PBL", 0, 0xff, &object(b"PBL", 3, 0, 0x70)[..0x70]);
        wrap.block(0x06, b"PBL", 0, 0x00, &object(b"PBL", 3, 1, 0x70)[..0x70]);
        assert_eq!(wrap.read().object_version(b"PBL"), Some((3, 1)));
    }

    /// Every reader takes a block with state bit 3 set without its checksum, and no other block.
    #[test]
    fn a_wrong_checksum_counts_unless_state_bit_3_is_set() {
        for (state, read) in [(0x0e, true), (0x06, false), (0x02, false)] {
            let mut im = standard(0x2_0000);
            let mut image = img();
            image[8] = b'X';
            let (een, list) = (object(b"EEN", 7, 0, 0x70), object(b"PBL", 2, 1, 0x70));
            for object in [&image, &een, &list] {
                let at = im.block(state, object[..3].try_into().unwrap(), 0, 4, object);
                im.bytes[at + 8] ^= 0xff;
            }
            let ir = im.read();
            assert_eq!(ir.img().unwrap()[8] == b'X', read, "{state:#x}");
            assert_eq!(ir.object_version(b"EEN").unwrap().0 == 7, read);
            let list = read_pbl_into(|addr| im.dword(addr), &mut [0; 1536]);
            assert_eq!(list.is_some(), read);
        }
    }

    /// `EEN` without overlapping blocks is valid as in stock `_nv037353rm`: all 112 bytes, right size and tag, any
    /// version, and a wrong block checksum only with state bit 3.
    #[test]
    fn een_is_valid_only_when_complete() {
        let valid = |state: u8, len: usize, size: u8, sum: u8| {
            let mut im = Image::new(0x2_0000);
            let mut een = object(b"EEN", 7, 3, 0x70);
            een[5] = size;
            let at = im.block(state, b"EEN", 0, 1, &een[..len]);
            im.bytes[at + 8] ^= sum;
            im.read().een_valid
        };
        assert!(valid(0x06, 0x70, 0x70, 0) && valid(0x0e, 0x70, 0x70, 1));
        assert!(!valid(0x06, 0x70, 0x70, 1), "checksum");
        assert!(!valid(0x06, 0x40, 0x70, 0), "part missing");
        assert!(!valid(0x06, 0x70, 0x60, 0), "size");
        assert!(!valid(0x0c, 0x70, 0x70, 0), "superseded");
        assert!(!Image::new(0x2_0000).read().een_valid);
        // `EEN` is read last: a failed read there also ends the read, but the rest is kept.
        let (mut im, een) = (standard(0x2_0000), object(b"EEN", 1, 0, 0x70));
        im.next -= 1;
        im.block(0x06, b"EEN", 0, 3, &een[..0x40]);
        let bad = PROM_BASE + im.block(0x06, b"EEN", 0x40, 3, &een[0x40..]) as u64 + 0x20;
        let (mut want, mut out, mut from_failure) = (im.read(), im.read(), 0);
        assert!(want.een_valid && want.img().is_some() && want.obd().is_some());
        assert!(!read_into(|_| None, &mut out) && out == Gp100InfoRom::EMPTY);
        let failing = |addr| {
            from_failure += u32::from(from_failure > 0 || addr == bad);
            im.dword(addr).filter(|_| from_failure == 0)
        };
        assert!(read_into(failing, &mut out));
        (want.een_valid, want.een_on) = (false, None);
        assert_eq!((from_failure, out), (1, want));
    }

    /// The first of the 26 dwords from byte 8 on that is not zero decides, by its number of set bits (`_nv037098rm`).
    #[test]
    fn een_asks_for_ecc_by_the_parity_of_its_first_dword_in_use() {
        // The first two as on GV100 boards with ECC off, the third as on two Tesla P100 with ECC on.
        for (words, on) in [
            (&[(0, u32::MAX), (1, u32::MAX)][..], false),
            (&[(0, 0xffff_fffc), (1, u32::MAX)], false),
            (&[(0, 0xffff_fffe), (1, u32::MAX)], true),
            (&[(1, 0x8000_0000), (2, 3)], true),
            (&[(25, 1)], true),
            (&[], false),
        ] {
            let (mut im, mut een) = (Image::new(0x2_0000), object(b"EEN", 1, 0, 0x70));
            for &(index, word) in words {
                een[8 + 4 * index..][..4].copy_from_slice(&word.to_le_bytes());
            }
            im.block(0x0e, b"EEN", 0, 1, &een);
            let ir = im.read();
            assert_eq!((ir.een_valid, ir.een_on), (true, Some(on)), "{words:x?}");
        }
        let (mut im, mut een) = (Image::new(0x2_0000), object(b"EEN", 1, 0, 0x70));
        een[8] = 1;
        im.block(0x0e, b"EEN", 0, 1, &een[..0x40]);
        let ir = im.read();
        assert!(!ir.een_valid && ir.een_on == Some(false), "part missing");
        let mut on = Gp100InfoRom { een_on: None, ..ir };
        assert_ne!(on, ir);
        on.clear();
        assert_eq!(on, Gp100InfoRom::EMPTY);
    }

    #[test]
    fn incomplete_or_mislabelled_objects_stay_absent() {
        // OBD with its second chunk missing.
        let mut im = Image::new(0x2_0000);
        im.block(0x02, b"OBD", 0, 0, &obd()[..0x70]);
        let ir = im.read();
        assert!(ir.found && ir.obd().is_none() && ir.img().is_none());
        assert_eq!(ir.object_version(b"OBD"), Some((1, 1)));
        // IMG whose object header says another size.
        let mut im = Image::new(0x2_0000);
        let mut i = img();
        i[5] = 0x50;
        im.block(0x02, b"IMG", 0, 0, &i);
        assert!(!im.read().image_version_into(&mut [0u8; 16]));
    }

    /// Stock's mount skips a block with state bit 0 set or a non-zero byte in the rest of its header,
    /// also when its checksum holds or state bit 3 waives it. An older copy then counts. The same goes
    /// for a superseded block (bit 1 clear) whose checksum state bit 3 waives.
    #[test]
    fn a_block_that_the_mount_skips_does_not_count() {
        let list = |sub| object(b"PBL", 2, sub, 0x70);
        for (state, reserved) in [0x07, 0x0f, 0x03, 0x0c, 0x08]
            .into_iter()
            .map(|s| (s, None))
            .chain(
                [0x06, 0x0e]
                    .into_iter()
                    .flat_map(|s| (9..16).map(move |at| (s, at)))
                    .flat_map(|(s, at)| [1, 0x80].map(|value| (s, Some((at, value))))),
            )
        {
            for older in [false, true] {
                let mut im = Image::new(0x2_0000);
                if older {
                    im.block(0x06, b"PBL", 0, 1, &list(1));
                    im.block(0x02, b"IMG", 0, 1, &img());
                }
                let mut newer = img();
                newer[8] = b'X';
                for object in [&list(0), &newer] {
                    let at = im.block(state, object[..3].try_into().unwrap(), 0, 2, object);
                    if let Some((reserved, value)) = reserved {
                        im.bytes[at + reserved] = value;
                        im.bytes[at + 8] = im.bytes[at + 8].wrapping_sub(value);
                    }
                }
                let (ir, mut buf) = (im.read(), [0u8; 1536]);
                let case = (state, reserved, older);
                let read = read_pbl_into(|addr| im.dword(addr), &mut buf).map(|_| buf[4]);
                assert_eq!(read, older.then_some(1), "{case:?}");
                assert_eq!(
                    ir.object_version(b"PBL"),
                    older.then_some((2, 1)),
                    "{case:?}"
                );
                assert_eq!(
                    ir.img().map(|img| img[8]),
                    older.then_some(b'T'),
                    "{case:?}"
                );
            }
        }
    }

    #[test]
    fn a_failed_read_stops_the_read() {
        let mut out = Gp100InfoRom::EMPTY;
        assert!(!read_into(|_| None, &mut out));
        assert_eq!(out, Gp100InfoRom::EMPTY);
        assert_eq!((out.found, out.area, out.area_size), (false, 0, 0));
        // A window full of register error words is content without a file system.
        for word in [0, u32::MAX, 0xbadf_1100] {
            assert!(!read_into(|_| Some(word), &mut out));
        }
    }

    #[test]
    fn a_failed_read_after_the_area_was_found_stops_the_read() {
        // The failed read hits the second OBD chunk's payload, after the area, IMG and the
        // block headers were read: nothing is kept and no dword is read after it.
        let im = standard(0x2_0000);
        let bad = 0x2_0000 + 3 * 0x80 + 0x40;
        let bytes = &im.bytes;
        let mut errored = false;
        let mut after = 0u32;
        let mut out = Gp100InfoRom::EMPTY;
        let found = read_into(
            |addr| {
                let at = (addr - PROM_BASE) as usize;
                if errored {
                    after += 1;
                }
                if at == bad {
                    errored = true;
                    return None;
                }
                Some(u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()))
            },
            &mut out,
        );
        assert!(!found);
        assert_eq!(after, 0);
        assert_eq!(out, Gp100InfoRom::EMPTY);
        assert!(out.obd().is_none() && out.img().is_none());
        assert_eq!(out.object_version(b"OBD"), None);
    }

    #[test]
    fn a_chunk_longer_than_its_block_gives_no_version() {
        // A current, checksum-valid block whose length byte says more than the 112
        // payload bytes a block holds is malformed: its header gives no version.
        let mut im = standard(0x2_0000);
        let at = im.block(0x06, b"PWR", 0, 0, &object(b"PWR", 2, 0, 0x70)[..0x70]);
        let b = &mut im.bytes[at..at + 0x80];
        b[6] = 0xff;
        b[8] = 0;
        let sum = b.iter().fold(0u8, |a, &x| a.wrapping_add(x));
        b[8] = 0u8.wrapping_sub(sum);
        let ir = im.read();
        assert_eq!(ir.object_version(b"PWR"), None);
        assert_eq!(ir.object_version(b"ECC"), Some((4, 1)));
    }

    #[test]
    fn read_pbl_into_reassembles_multiblock_pbl_with_stale_inner_checksum() {
        // Build a 1292-byte PBL v3.00 object spanning 12 chunks (>8 chunks, so
        // both lo and hi chunk arrays are exercised) with a deliberately stale
        // inner object checksum byte. Per-block checksums are valid, matching
        // real GP100/GV100 block-FS InfoROM images.
        let mut pbl = std::vec![0u8; 1292];
        pbl[0..3].copy_from_slice(b"PBL");
        pbl[3] = 3;
        pbl[4] = 0;
        pbl[5..7].copy_from_slice(&(1292u16).to_le_bytes());
        pbl[7] = 0x5a; // stale inner checksum (sum != 0 mod 256)
        pbl[8] = 12; // 4 KiB page size
        pbl[9] = 2; // 2 retired entries
        pbl[10] = 64; // v3 max cap
                      // Entry 0: ECC-on PFN 0x12345, ECC-off PFN 0x23456, cause=DBE (2 << 29), RBC 0xdeadbeef
        pbl[11..15].copy_from_slice(&0x0001_2345u32.to_le_bytes());
        pbl[523..527].copy_from_slice(&(0x0002_3456u32 | (2u32 << 29)).to_le_bytes());
        pbl[527..531].copy_from_slice(&0xdead_beefu32.to_le_bytes());
        // Entry 1: ECC-on PFN 0x34567, ECC-off PFN 0x45678, cause=SBE (1 << 29), RBC 0x12345678
        pbl[19..23].copy_from_slice(&0x0003_4567u32.to_le_bytes());
        pbl[531..535].copy_from_slice(&(0x0004_5678u32 | (1u32 << 29)).to_le_bytes());
        pbl[535..539].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        // v3.00 timestamps follow the 128 qwords (2 * 64 * 8 bytes after +11).
        pbl[1035..1039].copy_from_slice(&0x1122_3344u32.to_le_bytes());
        pbl[1039..1043].copy_from_slice(&0x5566_7788u32.to_le_bytes());

        let mut im = Image::new(0x2_0000);
        let mut off = 0usize;
        while off < pbl.len() {
            let chunk_len = (pbl.len() - off).min(0x70);
            im.block(0x06, b"PBL", off as u16, 1, &pbl[off..off + chunk_len]);
            off += chunk_len;
        }

        let bytes = &im.bytes;
        let mut buf = [0u8; 1536];
        let got = read_pbl_into(
            |addr| {
                let at = (addr - PROM_BASE) as usize;
                Some(u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()))
            },
            &mut buf,
        );
        assert_eq!(got, Some(1292));

        let mut entries = crate::gpu::vbios_devinit::PblEntries::new();
        // Strict flat-ROM parser still rejects the stale inner checksum.
        assert!(
            crate::gpu::vbios_devinit::parse_inforom_pbl_entries(&buf[..1292], &mut entries)
                .is_err()
        );
        // Block-FS parser accepts it and decodes both entries.
        let (hdr, count) = crate::gpu::vbios_devinit::parse_inforom_pbl_entries_with_checksum(
            &buf[..1292],
            false,
            &mut entries,
        )
        .expect("block-FS PBL should parse without inner checksum");
        assert_eq!((hdr.version, hdr.subversion, hdr.size), (3, 0, 1292));
        assert_eq!(count, 2);
        assert_eq!(entries.count, 2);
        assert_eq!(&entries.ecc_on[..2], &[0x12345, 0x34567]);
        assert_eq!(&entries.ecc_off[..2], &[0x23456, 0x45678]);
        assert_eq!(&entries.sources[..2], &[2, 1]);
        assert_eq!(&entries.rbc[..2], &[0xdead_beef, 0x1234_5678]);
        assert_eq!(&entries.timestamps[..2], &[0x1122_3344, 0x5566_7788]);

        // Also verify short chunks (64 bytes each -> 21 chunks, well beyond 8 per range).
        let mut short_im = Image::new(0x2_0000);
        let mut off = 0usize;
        while off < pbl.len() {
            let chunk_len = (pbl.len() - off).min(64);
            short_im.block(0x06, b"PBL", off as u16, 2, &pbl[off..off + chunk_len]);
            off += chunk_len;
        }
        let sbytes = &short_im.bytes;
        let mut sbuf = [0u8; 1536];
        let sgot = read_pbl_into(
            |addr| {
                let at = (addr - PROM_BASE) as usize;
                Some(u32::from_le_bytes(sbytes[at..at + 4].try_into().unwrap()))
            },
            &mut sbuf,
        );
        assert_eq!(sgot, Some(1292));
        assert_eq!(&sbuf[..1292], &pbl[..]);
    }

    /// The first block that [`with_list`] adds.
    const LIST: usize = 0x2_0000 + 7 * 0x80;

    /// [`standard`] plus a patterned PBL v2.01 in overlapping chunks. `word` is in OBD and in PBL.
    fn with_list(word: u32) -> (Image, Vec<u8>, Vec<u8>) {
        let (mut im, mut o, mut list) = (standard(0x2_0000), obd(), object(b"PBL", 2, 1, 336));
        drop(list.splice(8.., (1..=255).cycle().take(328)));
        for object in [&mut o, &mut list] {
            object[0x44..0x48].copy_from_slice(&word.to_le_bytes());
        }
        for at in [0, 0x60, 0xd0, 0x140] {
            im.block(0x06, b"PBL", at as u16, 1, &list[at..336.min(at + 0x70)]);
        }
        im.next = 2;
        im.block(0x02, b"OBD", 0, 0, &o[..0x70]);
        (im, o, list)
    }

    /// Flash holds any value: a dword that looks like a register error is content, both where the
    /// search looks for the area and inside a block.
    #[test]
    fn flash_words_that_look_like_register_errors_are_content() {
        for word in [0xbad0_0000u32, 0xbadb_9f99, 0xbadf_1100] {
            let (mut im, o, list) = with_list(word);
            for off in [0, 0x80, 0x1_ff80] {
                im.bytes[off..off + 4].copy_from_slice(&word.to_le_bytes());
            }
            let (ir, mut buf) = (im.read(), [0u8; 1536]);
            assert_eq!(ir.obd().unwrap()[..], o[..], "{word:#x}");
            assert_eq!(ir.object_version(b"PBL"), Some((2, 1)));
            assert_eq!(read_pbl_into(|addr| im.dword(addr), &mut buf), Some(336));
            assert_eq!(buf[..336], list[..]);
        }
    }

    /// A dword that reads right once and as a register error from then on is never used, and a
    /// failed read of the list stops it at once instead of counting as erased flash.
    #[test]
    fn a_dword_that_changes_or_fails_after_the_checksum_is_not_used() {
        let (im, _, _) = with_list(0);
        let changing = |bad: usize| {
            let (mut reads, im) = (0, &im);
            move |addr: u64| {
                let hit = addr == PROM_BASE + bad as u64;
                reads += u32::from(hit);
                im.dword(addr)
                    .map(|w| if hit && reads > 1 { 0xbadf_1100 } else { w })
            }
        };
        let (mut buf, mut out) = ([0u8; 1536], Gp100InfoRom::EMPTY);
        assert_eq!(read_pbl_into(changing(LIST + 0x18), &mut buf), None);
        assert!(read_into(changing(0x2_0000 + 2 * 0x80 + 0x40), &mut out));
        assert!(out.img().is_some() && out.obd().is_none());
        // A version comes from one read of its block, so a later change is not seen.
        assert!(read_into(changing(LIST + 0x10), &mut out));
        assert_eq!(out.object_version(b"PBL"), Some((2, 1)));
        for bad in [0, 0x1_0000, 0x2_0000, LIST, LIST + 0x40] {
            let mut reads_from_failure = 0;
            let failing = |addr| {
                let failed = reads_from_failure > 0 || addr == PROM_BASE + bad as u64;
                reads_from_failure += u32::from(failed);
                im.dword(addr).filter(|_| !failed)
            };
            assert_eq!(read_pbl_into(failing, &mut buf), None);
            assert_eq!(reads_from_failure, 1, "{bad:#x}");
        }
    }

    #[test]
    fn read_object_into_reassembles_4032b_ecc_v41_with_stale_inner_checksum() {
        let mut ecc = object(b"ECC", 4, 1, 4032);
        let p1 = 0x10 + 20;
        ecc[p1 + 10..p1 + 14].copy_from_slice(&7u32.to_le_bytes());
        ecc[p1 + 14] = 2;

        let mut im = Image::new(0x4_1000);
        let mut off = 0usize;
        while off < ecc.len() {
            let chunk_len = (ecc.len() - off).min(112);
            im.block(0x06, b"ECC", off as u16, 1, &ecc[off..off + chunk_len]);
            off += chunk_len;
        }
        let bytes = &im.bytes;
        let mut buf = [0u8; 4096];
        let got = read_object_into(
            |addr| {
                let at = (addr - PROM_BASE) as usize;
                Some(u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()))
            },
            b"ECC",
            &mut buf,
        );
        assert_eq!(got, Some(4032));

        let mut parts = [[0u32; 8]; 16];
        // Strict flat-ROM parser rejects the stale inner checksum, JFFS accepts it.
        assert!(!crate::gpu::vbios_devinit::parse_inforom_ecc_v41_into(
            &buf[..4032],
            &mut parts,
        ));
        assert!(
            crate::gpu::vbios_devinit::parse_inforom_ecc_v41_into_with_checksum(
                &buf[..4032],
                false,
                &mut parts,
            )
        );
        assert_eq!(parts[1], [0, 0, 0, 0, 7, 2, 0, 0]);
    }

    #[test]
    fn read_pbl_checked_presence_distinguishes_clean_fallback_absent_and_unmapped() {
        let mut buf = [0u8; 1536];
        let pbl = object(b"PBL", 2, 1, 336);

        // Live 0x55 0xaa PCI ROM with no JFFS -> NotPresent; unmapped 0xffffffff -> Failed.
        assert_eq!(
            read_pbl_checked_presence(
                |addr| Some(if addr == PROM_BASE {
                    0x0000_aa55
                } else {
                    u32::MAX
                }),
                &mut buf
            ),
            BlockFsPblRead::NotPresent
        );
        assert_eq!(
            read_pbl_checked_presence(|_| Some(u32::MAX), &mut buf),
            BlockFsPblRead::Failed
        );

        // Clean current PBL plus an obsolete (!current) corrupt PBL block -> FoundClean(336).
        let mut im_clean = Image::new(0x4_0000);
        im_clean.block(0x02, b"PBL", 0, 1, &pbl[..112]);
        im_clean.block(0x02, b"PBL", 112, 1, &pbl[112..224]);
        im_clean.block(0x02, b"PBL", 224, 1, &pbl[224..336]);
        let obs_at = im_clean.block(0x04, b"PBL", 0, 2, &pbl[..112]);
        im_clean.bytes[obs_at + 20] ^= 0xff;
        assert_eq!(
            read_pbl_checked_presence(|addr| im_clean.dword(addr), &mut buf),
            BlockFsPblRead::FoundClean(336)
        );

        // Corrupt newest current PBL block + intact older copy -> FoundFallback(336) (still
        // recovers retired pages while refusing carve verification; read_pbl_into keeps Some).
        let mut im_fallback = Image::new(0x4_0000);
        im_fallback.block(0x02, b"PBL", 0, 1, &pbl[..112]);
        im_fallback.block(0x02, b"PBL", 112, 1, &pbl[112..224]);
        im_fallback.block(0x02, b"PBL", 224, 1, &pbl[224..336]);
        let bad_newer = im_fallback.block(0x02, b"PBL", 0, 2, &pbl[..112]);
        im_fallback.bytes[bad_newer + 20] ^= 0xff;
        assert_eq!(
            read_pbl_checked_presence(|addr| im_fallback.dword(addr), &mut buf),
            BlockFsPblRead::FoundFallback(336)
        );
        assert_eq!(
            read_pbl_into(|addr| im_fallback.dword(addr), &mut buf),
            Some(336)
        );

        // Transient checksum glitch on seq-2 ONLY during reassembly (subsequent integrity pass
        // reads clean bytes) must still report FoundFallback(336).
        let mut im_transient = Image::new(0x4_0000);
        im_transient.block(0x02, b"PBL", 0, 1, &pbl[..112]);
        im_transient.block(0x02, b"PBL", 112, 1, &pbl[112..224]);
        im_transient.block(0x02, b"PBL", 224, 1, &pbl[224..336]);
        let seq2_at = im_transient.block(0x02, b"PBL", 0, 2, &pbl[..112]);
        let glitch_addr = PROM_BASE + u64::from(seq2_at as u32 + 20);
        let mut glitched = false;
        assert_eq!(
            read_pbl_checked_presence(
                |addr| {
                    let mut w = im_transient.dword(addr)?;
                    if addr == glitch_addr && !glitched {
                        glitched = true;
                        w ^= 0xff;
                    }
                    Some(w)
                },
                &mut buf
            ),
            BlockFsPblRead::FoundFallback(336)
        );

        // Transport read failure during the post-reassembly integrity audit must preserve the
        // already-reconstructed PBL (for retired-page exclusions) as FoundFallback rather than
        // discarding it, while keeping PMU I2C carve verification fail-closed.
        let mut clean_reads = 0usize;
        let last_blk_addr = PROM_BASE + u64::from(obs_at as u32);
        assert_eq!(
            read_pbl_checked_presence(
                |addr| {
                    if addr == last_blk_addr {
                        clean_reads += 1;
                        if clean_reads > 3 {
                            return None;
                        }
                    }
                    im_clean.dword(addr)
                },
                &mut buf
            ),
            BlockFsPblRead::FoundFallback(336)
        );

        // Corrupting only the newest current PBL block's tag (leaving checksum stale and state
        // bit 3 clear) must demote recovery of the older intact copy to FoundFallback(336).
        let mut im_bad_tag = Image::new(0x4_0000);
        im_bad_tag.block(0x02, b"PBL", 0, 1, &pbl[..112]);
        im_bad_tag.block(0x02, b"PBL", 112, 1, &pbl[112..224]);
        im_bad_tag.block(0x02, b"PBL", 224, 1, &pbl[224..336]);
        let bad_tag_blk = im_bad_tag.block(0x02, b"PBL", 0, 2, &pbl[..112]);
        im_bad_tag.bytes[bad_tag_blk + 1] ^= 0x01; // damage tag byte without recomputing checksum
        assert_eq!(
            read_pbl_checked_presence(|addr| im_bad_tag.dword(addr), &mut buf),
            BlockFsPblRead::FoundFallback(336)
        );
    }

    #[test]
    fn read_pbl_checked_presence_confirms_jffs_area_without_pbl() {
        let mut buf = [0u8; 1536];
        let build_rom_dir = |len: usize, tags: &[&[u8; 3]]| -> Vec<u8> {
            let mut rom = std::vec![0u8; len];
            rom[0..3].copy_from_slice(b"ROM");
            rom[3] = 1;
            rom[4] = 1;
            rom[5..7].copy_from_slice(&(len as u16).to_le_bytes());
            for (i, tag) in tags.iter().enumerate() {
                let off = 14 + i * 5;
                rom[off..off + 3].copy_from_slice(*tag);
                rom[off + 3..off + 5].copy_from_slice(&0x0040u16.to_le_bytes());
            }
            rom
        };

        // 1. Clean JFFS with 64-byte ROM (Quadro P4000 layout: IMG, OBD, OEM, BBX, PPO, OCT) -> AbsentInArea.
        let rom64 = build_rom_dir(0x40, &[b"IMG", b"OBD", b"OEM", b"BBX", b"PPO", b"OCT"]);
        let mut im64 = Image::new(0x3_a600);
        im64.block(0x02, b"ROM", 0, 0, &rom64);
        assert_eq!(
            read_pbl_checked_presence(|addr| im64.dword(addr), &mut buf),
            BlockFsPblRead::AbsentInArea
        );

        // 2. Clean JFFS with 112-byte ROM without PBL -> AbsentInArea.
        let rom112 = build_rom_dir(0x70, &[b"IMG", b"OBD", b"OEM", b"BBX", b"PPO", b"OCT"]);
        let mut im112 = Image::new(0x3_a600);
        im112.block(0x02, b"ROM", 0, 0, &rom112);
        assert_eq!(
            read_pbl_checked_presence(|addr| im112.dword(addr), &mut buf),
            BlockFsPblRead::AbsentInArea
        );

        // 3. ROM lists PBL, but PBL blocks are missing -> Failed.
        let rom_pbl = build_rom_dir(0x40, &[b"IMG", b"OBD", b"OEM", b"PBL"]);
        let mut im_listed = Image::new(0x3_a600);
        im_listed.block(0x02, b"ROM", 0, 0, &rom_pbl);
        assert_eq!(
            read_pbl_checked_presence(|addr| im_listed.dword(addr), &mut buf),
            BlockFsPblRead::Failed
        );

        // 4. JFFS with no ROM directory -> Failed.
        let img_obj = object(b"IMG", 1, 0, IMG_SIZE);
        let mut im_no_rom = Image::new(0x3_a600);
        im_no_rom.block(0x02, b"IMG", 0, 0, &img_obj);
        assert_eq!(
            read_pbl_checked_presence(|addr| im_no_rom.dword(addr), &mut buf),
            BlockFsPblRead::Failed
        );

        // 5. Valid ROM (no PBL) + one corrupt current non-PBL block -> Failed.
        let mut im_bad_other = Image::new(0x3_a600);
        im_bad_other.block(0x02, b"ROM", 0, 0, &rom64);
        let bad_at = im_bad_other.block(0x02, b"IMG", 0, 0, &img_obj);
        im_bad_other.bytes[bad_at + 20] ^= 0xff;
        assert_eq!(
            read_pbl_checked_presence(|addr| im_bad_other.dword(addr), &mut buf),
            BlockFsPblRead::Failed
        );

        // 6. Valid ROM (no PBL) + one unlisted current PBL block (valid checksum, incomplete) -> Failed.
        let mut im_unlisted_pbl = Image::new(0x3_a600);
        im_unlisted_pbl.block(0x02, b"ROM", 0, 0, &rom64);
        im_unlisted_pbl.block(0x02, b"PBL", 112, 1, &[0u8; 32]);
        assert_eq!(
            read_pbl_checked_presence(|addr| im_unlisted_pbl.dword(addr), &mut buf),
            BlockFsPblRead::Failed
        );

        // 7. Two intact overlapping current ROM blocks (first lists PBL, higher-seq second omits PBL) -> Failed.
        let mut im_overlap = Image::new(0x3_a600);
        im_overlap.block(0x02, b"ROM", 0, 0, &rom_pbl);
        im_overlap.block(0x02, b"ROM", 0, 1, &rom64);
        assert_eq!(
            read_pbl_checked_presence(|addr| im_overlap.dword(addr), &mut buf),
            BlockFsPblRead::Failed
        );

        // 8. Two intact non-overlapping current ROM blocks forming a valid 64-byte ROM without PBL -> AbsentInArea.
        let mut im_split = Image::new(0x3_a600);
        im_split.block(0x02, b"ROM", 0, 0, &rom64[..0x20]);
        im_split.block(0x02, b"ROM", 0x20, 0, &rom64[0x20..]);
        assert_eq!(
            read_pbl_checked_presence(|addr| im_split.dword(addr), &mut buf),
            BlockFsPblRead::AbsentInArea
        );

        // 9. Non-overlapping gapped ROM blocks (0..0x14 and 0x28..0x40, missing 0x14..0x28) -> Failed.
        let mut im_gapped = Image::new(0x3_a600);
        im_gapped.block(0x02, b"ROM", 0, 0, &rom64[..0x14]);
        im_gapped.block(0x02, b"ROM", 0x28, 0, &rom64[0x28..]);
        assert_eq!(
            read_pbl_checked_presence(|addr| im_gapped.dword(addr), &mut buf),
            BlockFsPblRead::Failed
        );

        // 10. Transient PROM read failure on first data-block header during initial PBL lookup
        //     must return Failed even when the retry in jffs_area_confirmed_without_pbl succeeds.
        let first_hdr = 0x30_0000 + u64::from(0x3_a600 + BLOCK);
        let mut injected = false;
        assert_eq!(
            read_pbl_checked_presence(
                |addr| {
                    if addr == first_hdr && !injected {
                        injected = true;
                        return None;
                    }
                    im64.dword(addr)
                },
                &mut buf
            ),
            BlockFsPblRead::Failed
        );
        assert!(injected);
    }
}
