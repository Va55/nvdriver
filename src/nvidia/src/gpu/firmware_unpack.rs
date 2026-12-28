//! Bounded whole-blob unpack for original packed firmware descriptors. Original
//! 017871/017875 selects raw DEFLATE with flagbit0, using a32KiB history window.
//! All storage/workspace belongs to the caller; decoded bytes are NOT a signed
//! firmware compatibility/authentication or GPU-ready proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Empty,
    InputBounds,
    OutputBounds,
    InvalidBlock,
    InvalidTree,
    InvalidCode,
    InvalidRepeat,
    InvalidDistance,
    SizeMismatch,
    Budget,
    Alignment,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failure {
    pub kind: Kind,
    pub input_bits: usize,
    pub output_bytes: usize,
}
#[derive(Clone, Copy)]
pub struct Header {
    pub decoded_size: u32,
    pub flags: u32,
}
#[derive(Clone, Copy)]
pub enum Role {
    Primary,
    Metadata,
}
#[derive(Clone, Copy)]
pub struct Limits {
    pub max_output: usize,
    pub max_blocks: u32,
    pub max_symbols: u64,
}
pub struct Decoded {
    bytes: usize,
    consumed: usize,
}
impl Decoded {
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    pub fn input_consumed(&self) -> usize {
        self.consumed
    }
}
impl Header {
    /// Original012101 roles: primary allocation rounds to256; metadata must be
    /// word-sized. Overflow is rejected instead of reproducing unsafe wrapping.
    pub fn allocation_size(self, role: Role) -> Result<usize, Kind> {
        if self.decoded_size == 0 {
            return Err(Kind::Empty);
        }
        match role {
            Role::Primary => self
                .decoded_size
                .checked_add(255)
                .map(|n| (n & !255) as usize)
                .ok_or(Kind::OutputBounds),
            Role::Metadata => {
                if self.decoded_size & 3 != 0 {
                    Err(Kind::Alignment)
                } else {
                    Ok(self.decoded_size as usize)
                }
            }
        }
    }
}
struct Table<const N: usize> {
    count: [u16; 16],
    first: [u16; 16],
    offset: [u16; 16],
    symbols: [u16; N],
    bits: u8,
}
impl<const N: usize> Table<N> {
    const fn new() -> Self {
        Self {
            count: [0; 16],
            first: [0; 16],
            offset: [0; 16],
            symbols: [0; N],
            bits: 0,
        }
    }
    /// Canonical Huffman table from code lengths (RFC 1951 3.2.2), with zlib's
    /// `inflate_table` acceptance rule: an over-subscribed set is invalid, and so
    /// is an incomplete one, except an empty set and, when `single` is set
    /// (literal/length and distance codes, not the code-length code), a set
    /// whose longest code is one bit.
    fn build(&mut self, lengths: &[u8], single: bool) -> Result<(), Kind> {
        if lengths.len() > N {
            return Err(Kind::InvalidTree);
        }
        crate::mmu::fill_slice(&mut self.count, 0);
        self.bits = 0;
        for &length in lengths {
            if length > 15 {
                return Err(Kind::InvalidTree);
            }
            if length != 0 {
                self.count[length as usize] += 1;
                self.bits = self.bits.max(length);
            }
        }
        let mut code = 0u32;
        let mut position = 0u16;
        for bits in 1..16 {
            code = (code + u32::from(self.count[bits - 1])) << 1;
            if code + u32::from(self.count[bits]) > 1u32 << bits {
                return Err(Kind::InvalidTree);
            }
            self.first[bits] = code as u16;
            self.offset[bits] = position;
            position += self.count[bits];
        }
        // After the 15-bit row, `code + count[15]` is the number of 15-bit code
        // slots the set uses; a complete set uses all 1 << 15 of them.
        let incomplete = code + u32::from(self.count[15]) < 1u32 << 15;
        if self.bits != 0 && incomplete && !(single && self.bits == 1) {
            return Err(Kind::InvalidTree);
        }
        let mut next = self.offset;
        for (symbol, &length) in lengths.iter().enumerate() {
            if length != 0 {
                let i = next[length as usize] as usize;
                self.symbols[i] = symbol as u16;
                next[length as usize] += 1;
            }
        }
        Ok(())
    }
    fn decode(&self, input: &mut Bits<'_>) -> Result<u16, Kind> {
        let mut code = 0u32;
        for bits in 1..=usize::from(self.bits) {
            code = (code << 1) | input.take(1)?;
            let first = u32::from(self.first[bits]);
            if code >= first && code - first < u32::from(self.count[bits]) {
                return Ok(self.symbols[usize::from(self.offset[bits]) + (code - first) as usize]);
            }
        }
        Err(Kind::InvalidCode)
    }
}
/// About1.3KiB; retain in caller/heap storage for kernel use, not a recursive
/// decoder frame. It contains no borrowed firmware or native allocation state.
/// Plain integer/array scratch storage. The all-zero bit pattern is valid and
/// equivalent to `new()`, including when supplied by a zeroing OS allocator.
/// Keep that initialization contract when extending this type.
pub struct Workspace {
    literal: Table<288>,
    distance: Table<32>,
    length_code: Table<19>,
    lengths: [u8; 320],
}
impl Workspace {
    pub const fn new() -> Self {
        Self {
            literal: Table::new(),
            distance: Table::new(),
            length_code: Table::new(),
            lengths: [0; 320],
        }
    }
}
impl Default for Workspace {
    fn default() -> Self {
        Self::new()
    }
}
struct Bits<'a> {
    bytes: &'a [u8],
    position: usize,
}
impl Bits<'_> {
    fn take(&mut self, n: u8) -> Result<u32, Kind> {
        let mut value = 0;
        for bit in 0..n {
            let byte = *self.bytes.get(self.position / 8).ok_or(Kind::InputBounds)?;
            value |= u32::from((byte >> (self.position & 7)) & 1) << bit;
            self.position = self.position.checked_add(1).ok_or(Kind::InputBounds)?;
        }
        Ok(value)
    }
}
struct Decoder<'a, 'b> {
    input: Bits<'a>,
    output: &'b mut [u8],
    written: usize,
    limits: Limits,
    symbols: u64,
}
const ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];
const LENGTH_BASE: [usize; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DISTANCE_BASE: [usize; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
impl Decoder<'_, '_> {
    fn symbol(&mut self) -> Result<(), Kind> {
        if self.symbols >= self.limits.max_symbols {
            return Err(Kind::Budget);
        }
        self.symbols += 1;
        Ok(())
    }
    fn emit(&mut self, value: u8) -> Result<(), Kind> {
        *self
            .output
            .get_mut(self.written)
            .ok_or(Kind::OutputBounds)? = value;
        self.written += 1;
        Ok(())
    }
    fn tables(&mut self, workspace: &mut Workspace, dynamic: bool) -> Result<(), Kind> {
        if !dynamic {
            for (i, length) in workspace.lengths[..288].iter_mut().enumerate() {
                *length = match i {
                    0..=143 => 8,
                    144..=255 => 9,
                    256..=279 => 7,
                    _ => 8,
                };
            }
            crate::le::idx::fill(&mut workspace.lengths[288..320], 5);
            workspace.literal.build(&workspace.lengths[..288], true)?;
            workspace
                .distance
                .build(&workspace.lengths[288..320], true)?;
            return Ok(());
        }
        let literals = self.input.take(5)? as usize + 257;
        let distances = self.input.take(5)? as usize + 1;
        let codes = self.input.take(4)? as usize + 4;
        if literals > 286 {
            return Err(Kind::InvalidTree);
        }
        crate::le::idx::zero(&mut workspace.lengths[..19]);
        for &position in &ORDER[..codes] {
            workspace.lengths[position] = self.input.take(3)? as u8;
        }
        workspace
            .length_code
            .build(&workspace.lengths[..19], false)?;
        let total = literals + distances;
        let mut index = 0;
        while index < total {
            let symbol = workspace.length_code.decode(&mut self.input)?;
            let (value, count) = match symbol {
                0..=15 => (symbol as u8, 1),
                16 => {
                    if index == 0 {
                        return Err(Kind::InvalidRepeat);
                    }
                    (
                        workspace.lengths[index - 1],
                        self.input.take(2)? as usize + 3,
                    )
                }
                17 => (0, self.input.take(3)? as usize + 3),
                18 => (0, self.input.take(7)? as usize + 11),
                _ => return Err(Kind::InvalidRepeat),
            };
            let end = index
                .checked_add(count)
                .filter(|n| *n <= total)
                .ok_or(Kind::InvalidRepeat)?;
            crate::le::idx::fill(&mut workspace.lengths[index..end], value);
            index = end;
        }
        if workspace.lengths[256] == 0 {
            return Err(Kind::InvalidTree);
        }
        workspace
            .literal
            .build(&workspace.lengths[..literals], true)?;
        workspace
            .distance
            .build(&workspace.lengths[literals..total], true)?;
        Ok(())
    }
    fn compressed(&mut self, workspace: &Workspace) -> Result<(), Kind> {
        loop {
            self.symbol()?;
            match workspace.literal.decode(&mut self.input)? {
                value @ 0..=255 => self.emit(value as u8)?,
                256 => return Ok(()),
                value @ 257..=285 => {
                    let index = usize::from(value - 257);
                    let length =
                        LENGTH_BASE[index] + self.input.take(LENGTH_EXTRA[index])? as usize;
                    let code = usize::from(workspace.distance.decode(&mut self.input)?);
                    if code >= 30 {
                        return Err(Kind::InvalidDistance);
                    }
                    let extra = if code < 4 { 0 } else { (code / 2 - 1) as u8 };
                    let distance = DISTANCE_BASE[code] + self.input.take(extra)? as usize;
                    if distance > self.written || distance > 32768 {
                        return Err(Kind::InvalidDistance);
                    }
                    if self
                        .written
                        .checked_add(length)
                        .filter(|end| *end <= self.output.len())
                        .is_none()
                    {
                        return Err(Kind::OutputBounds);
                    }
                    for _ in 0..length {
                        let value = self.output[self.written - distance];
                        self.emit(value)?;
                    }
                }
                _ => return Err(Kind::InvalidCode),
            }
        }
    }
    fn run(&mut self, workspace: &mut Workspace) -> Result<(), Kind> {
        for _ in 0..self.limits.max_blocks {
            let final_block = self.input.take(1)? != 0;
            match self.input.take(2)? {
                0 => {
                    self.input.position = self
                        .input
                        .position
                        .checked_add(7)
                        .ok_or(Kind::InputBounds)?
                        & !7;
                    let length = self.input.take(16)? as u16;
                    let inverse = self.input.take(16)? as u16;
                    if length != !inverse {
                        return Err(Kind::InvalidBlock);
                    }
                    for _ in 0..length {
                        self.symbol()?;
                        let value = self.input.take(8)? as u8;
                        self.emit(value)?;
                    }
                }
                1 => {
                    self.tables(workspace, false)?;
                    self.compressed(workspace)?;
                }
                2 => {
                    self.tables(workspace, true)?;
                    self.compressed(workspace)?;
                }
                _ => return Err(Kind::InvalidBlock),
            }
            if final_block {
                return Ok(());
            }
        }
        Err(Kind::Budget)
    }
}
/// Decode a complete bounded packed descriptor. Partial output survives errors
/// for owner cleanup, but only full success returns Decoded. Trailing container
/// bytes are not interpreted; input_consumed identifies the stream end.
pub fn unpack(
    header: Header,
    storage: &[u8],
    output: &mut [u8],
    workspace: &mut Workspace,
    limits: Limits,
) -> Result<Decoded, Failure> {
    let expected = header.decoded_size as usize;
    let fail = |kind| Failure {
        kind,
        input_bits: 0,
        output_bytes: 0,
    };
    if expected == 0 {
        return Err(fail(Kind::Empty));
    }
    if expected > limits.max_output || expected > output.len() {
        return Err(fail(Kind::OutputBounds));
    }
    if header.flags & 1 == 0 {
        let source = storage
            .get(..expected)
            .ok_or_else(|| fail(Kind::InputBounds))?;
        crate::le::idx::copy(&mut output[..expected], source);
        return Ok(Decoded {
            bytes: expected,
            consumed: expected,
        });
    }
    let mut decoder = Decoder {
        input: Bits {
            bytes: storage,
            position: 0,
        },
        output: &mut output[..expected],
        written: 0,
        limits,
        symbols: 0,
    };
    let result = decoder.run(workspace).and({
        if decoder.written == expected {
            Ok(())
        } else {
            Err(Kind::SizeMismatch)
        }
    });
    match result {
        Ok(()) => Ok(Decoded {
            bytes: decoder.written,
            consumed: decoder.input.position.div_ceil(8),
        }),
        Err(kind) => Err(Failure {
            kind,
            input_bits: decoder.input.position,
            output_bytes: decoder.written,
        }),
    }
}

#[cfg(test)]
#[path = "firmware_unpack_tests.rs"]
mod tests;
