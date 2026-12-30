//! Little-endian scalar reads that zero-fill a short buffer instead of
//! panicking. This is the same contract as the original formatted readers
//! (`gpu::rom_bit::read`) and the ABI codecs' length-checked paths: malformed
//! or truncated hardware/oracle data reads as zero rather than taking the
//! driver down. Callers that must reject a short buffer check its length first.

/// Copy `N` bytes at `offset`, zero-filling any byte outside `bytes`.
pub(crate) fn array<const N: usize>(bytes: &[u8], offset: usize) -> [u8; N] {
    let mut out = [0u8; N];
    for (index, slot) in out.iter_mut().enumerate() {
        *slot = bytes
            .get(offset.saturating_add(index))
            .copied()
            .unwrap_or(0);
    }
    out
}

/// Read a `u16`; bytes past the end of `bytes` are zero.
pub(crate) fn u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(array(bytes, offset))
}

/// Read a `u32`; bytes past the end of `bytes` are zero.
pub(crate) fn u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(array(bytes, offset))
}

/// Read a `u64`; bytes past the end of `bytes` are zero.
pub(crate) fn u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(array(bytes, offset))
}

/// Bounds-checked little-endian reads for decoders that reject a short buffer:
/// `None` when the value does not lie wholly inside `bytes`.
pub mod get {
    /// The `N` bytes at `off`.
    #[inline]
    pub fn array<const N: usize>(bytes: &[u8], off: usize) -> Option<[u8; N]> {
        bytes.get(off..)?.first_chunk().copied()
    }

    /// Read a `u16` at `off`.
    #[inline]
    pub fn u16(bytes: &[u8], off: usize) -> Option<u16> {
        array(bytes, off).map(u16::from_le_bytes)
    }

    /// Read a `u32` at `off`.
    #[inline]
    pub fn u32(bytes: &[u8], off: usize) -> Option<u32> {
        array(bytes, off).map(u32::from_le_bytes)
    }

    /// Read a `u64` at `off`.
    #[inline]
    pub fn u64(bytes: &[u8], off: usize) -> Option<u64> {
        array(bytes, off).map(u64::from_le_bytes)
    }
}

/// Little-endian writes that store nothing when the value does not lie wholly
/// inside `bytes`, the counterpart of [`get`] for length-checked encoders.
pub(crate) mod set {
    /// Store `value` at `off` if all `N` bytes fit.
    #[inline]
    pub(crate) fn array<const N: usize>(bytes: &mut [u8], off: usize, value: [u8; N]) {
        if let Some(slot) = bytes.get_mut(off..).and_then(|tail| tail.first_chunk_mut()) {
            *slot = value;
        }
    }

    /// Write `v` as a little-endian `u16` at `off` if it fits.
    #[inline]
    pub(crate) fn u16(bytes: &mut [u8], off: usize, v: u16) {
        array(bytes, off, v.to_le_bytes());
    }

    /// Write `v` as a little-endian `u32` at `off` if it fits.
    #[inline]
    pub(crate) fn u32(bytes: &mut [u8], off: usize, v: u32) {
        array(bytes, off, v.to_le_bytes());
    }

    /// Write `v` as a little-endian `u64` at `off` if it fits.
    #[inline]
    pub(crate) fn u64(bytes: &mut [u8], off: usize, v: u64) {
        array(bytes, off, v.to_le_bytes());
    }
}

/// Little-endian accessors that index the slice directly, so an offset past the end panics
/// (a `UD2` in the kernel build) exactly like the open-coded `bytes[off]` reads they replace.
/// Use these where the caller has already sized the buffer and a short one is a driver bug;
/// use the zero-fill readers above for untrusted data. The copy and zero loops take a value from
/// `black_box` so the kernel object never calls `memcpy`/`memset`.
pub mod idx {
    /// Read a `u16` at `off`.
    #[inline]
    pub fn u16(bytes: &[u8], off: usize) -> u16 {
        u16::from_le_bytes([bytes[off], bytes[off + 1]])
    }

    /// Read a `u32` at `off`.
    #[inline]
    pub fn u32(bytes: &[u8], off: usize) -> u32 {
        u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
    }

    /// Read a `u64` at `off`.
    #[inline]
    pub fn u64(bytes: &[u8], off: usize) -> u64 {
        u64::from_le_bytes([
            bytes[off],
            bytes[off + 1],
            bytes[off + 2],
            bytes[off + 3],
            bytes[off + 4],
            bytes[off + 5],
            bytes[off + 6],
            bytes[off + 7],
        ])
    }

    /// Write `v` as a little-endian `u16` at `off`.
    #[inline]
    pub fn put_u16(bytes: &mut [u8], off: usize, v: u16) {
        let b = v.to_le_bytes();
        bytes[off] = b[0];
        bytes[off + 1] = b[1];
    }

    /// Write `v` as a little-endian `u32` at `off`.
    #[inline]
    pub fn put_u32(bytes: &mut [u8], off: usize, v: u32) {
        let b = v.to_le_bytes();
        bytes[off] = b[0];
        bytes[off + 1] = b[1];
        bytes[off + 2] = b[2];
        bytes[off + 3] = b[3];
    }

    /// Write `v` as a little-endian `u64` at `off`.
    #[inline]
    pub fn put_u64(bytes: &mut [u8], off: usize, v: u64) {
        let b = v.to_le_bytes();
        let mut i = 0usize;
        while i < 8 {
            bytes[off + i] = b[i];
            i += 1;
        }
    }

    /// Write `v` as a little-endian `u32` at `off`, each byte through `black_box` so a run of
    /// these stores is never merged into a `memset` call.
    #[inline(always)]
    pub fn put_u32_opaque(bytes: &mut [u8], off: usize, v: u32) {
        let b = v.to_le_bytes();
        bytes[off] = core::hint::black_box(b[0]);
        bytes[off + 1] = core::hint::black_box(b[1]);
        bytes[off + 2] = core::hint::black_box(b[2]);
        bytes[off + 3] = core::hint::black_box(b[3]);
    }

    /// Byte-wise equality of `a` and `b` (lengths included), through `black_box` so the loop
    /// never becomes a `memcmp`/`bcmp` call.
    pub fn eq(a: &[u8], b: &[u8]) -> bool {
        if a.len() != b.len() {
            return false;
        }
        let mut i = 0;
        while i < a.len() {
            if core::hint::black_box(a[i]) != b[i] {
                return false;
            }
            i += 1;
        }
        true
    }

    /// Copy `min(dst.len(), src.len())` bytes from the start of `src` to the start of `dst`,
    /// 8 at a time.
    ///
    /// What is stored is XORed with a zero from `black_box`. The compiler cannot see that it is
    /// what was loaded, so the loop never becomes a `memcpy` call. A `black_box` around each word
    /// does that too, but takes every word through the stack. Not inlined: the loops would make the
    /// callers' stack frames and the module larger.
    #[inline(never)]
    pub fn copy(dst: &mut [u8], src: &[u8]) {
        let n = dst.len().min(src.len());
        let zero = core::hint::black_box(0u64);
        let (dst_words, dst_tail) = dst[..n].as_chunks_mut::<8>();
        let (src_words, src_tail) = src[..n].as_chunks::<8>();
        for (d, s) in dst_words.iter_mut().zip(src_words) {
            *d = (u64::from_ne_bytes(*s) ^ zero).to_ne_bytes();
        }
        for (d, s) in dst_tail.iter_mut().zip(src_tail) {
            *d = *s ^ zero as u8;
        }
    }

    /// Copy equal-length typed slices element by element.
    pub(crate) fn copy_slice<T: Copy>(dst: &mut [T], src: &[T]) {
        assert_eq!(dst.len(), src.len());
        for (slot, &value) in dst.iter_mut().zip(src) {
            *slot = value;
        }
    }

    /// Copy `len` elements from `buf[src..src + len]` to `buf[dst..dst + len]`, handling overlap
    /// one scalar at a time through `black_box` to keep `memmove` and `memcpy` out of the kernel object.
    #[inline]
    pub fn copy_within<T: Copy>(buf: &mut [T], src: usize, len: usize, dst: usize) {
        assert!(src.checked_add(len).is_some_and(|end| end <= buf.len()));
        assert!(dst.checked_add(len).is_some_and(|end| end <= buf.len()));
        if dst > src {
            let mut i = len;
            while i > 0 {
                i -= 1;
                buf[dst + i] = core::hint::black_box(buf[src + i]);
            }
        } else if dst < src {
            let mut i = 0usize;
            while i < len {
                buf[dst + i] = core::hint::black_box(buf[src + i]);
                i += 1;
            }
        }
    }

    /// Fill every byte of `dst` with `value`, 8 at a time. The fill word comes from `black_box`,
    /// so the loop never becomes a `memset` call; a loop of equal bytes would, so each byte of
    /// the tail has its own. Not inlined, like [`copy`].
    #[inline(never)]
    pub fn fill(dst: &mut [u8], value: u8) {
        // hygiene-allow: prevents LLVM from lowering le::idx::fill word loop to memset
        let word = core::hint::black_box(u64::from_ne_bytes([value; 8])).to_ne_bytes();
        let (words, tail) = dst.as_chunks_mut::<8>();
        for chunk in words {
            *chunk = word;
        }
        for byte in tail {
            // hygiene-allow: prevents LLVM from lowering le::idx::fill tail loop to memset
            *byte = core::hint::black_box(value);
        }
    }

    /// Zero every byte of `dst` via [`fill`], never lowering to `memset`.
    #[inline]
    pub fn zero(dst: &mut [u8]) {
        fill(dst, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::idx;

    /// Every length and alignment around the word size: the bytes of the shorter slice are copied
    /// or zeroed, and nothing next to them.
    #[test]
    fn copy_and_zero_take_every_byte_and_no_other() {
        let src: [u8; 64] = core::array::from_fn(|i| i as u8 + 1);
        for len in 0..=40 {
            for (to, from) in [(0, 0), (3, 0), (0, 5), (1, 7), (8, 8)] {
                for (dst_more, src_more) in [(0, 0), (9, 0), (0, 9)] {
                    let mut dst = [0xa5u8; 64];
                    idx::copy(
                        &mut dst[to..to + len + dst_more],
                        &src[from..from + len + src_more],
                    );
                    for (i, &byte) in dst.iter().enumerate() {
                        let copied = (to..to + len).contains(&i);
                        let want = if copied { src[i - to + from] } else { 0xa5 };
                        assert_eq!(byte, want, "copy of {len} at {to} from {from}, byte {i}");
                    }
                }
                let mut dst = src;
                idx::zero(&mut dst[to..to + len]);
                for (i, &byte) in dst.iter().enumerate() {
                    let want = if (to..to + len).contains(&i) {
                        0
                    } else {
                        src[i]
                    };
                    assert_eq!(byte, want, "zero of {len} at {to}, byte {i}");
                }
            }
        }
    }

    #[test]
    fn fill_writes_every_byte_in_range_and_no_other() {
        let base: [u8; 64] = core::array::from_fn(|i| i as u8 + 1);
        for value in [0x00u8, 0x5a, 0xff] {
            for len in 0..=40 {
                for to in [0, 1, 3, 7, 8] {
                    let mut dst = base;
                    idx::fill(&mut dst[to..to + len], value);
                    for (i, &byte) in dst.iter().enumerate() {
                        let want = if (to..to + len).contains(&i) {
                            value
                        } else {
                            base[i]
                        };
                        assert_eq!(byte, want, "fill {value:#x} of {len} at {to}, byte {i}");
                    }
                }
            }
        }
    }

    #[test]
    fn copy_within_handles_overlap_forward_backward_and_noop() {
        let mut buf = [0u8, 1, 2, 3, 4, 5, 6, 7];
        idx::copy_within(&mut buf, 1, 4, 3);
        assert_eq!(buf, [0, 1, 2, 1, 2, 3, 4, 7]);

        idx::copy_within(&mut buf, 3, 4, 1);
        assert_eq!(buf, [0, 1, 2, 3, 4, 3, 4, 7]);

        idx::copy_within(&mut buf, 2, 3, 2);
        assert_eq!(buf, [0, 1, 2, 3, 4, 3, 4, 7]);

        idx::copy_within(&mut buf, 8, 0, 8);
        assert_eq!(buf, [0, 1, 2, 3, 4, 3, 4, 7]);
    }
}
