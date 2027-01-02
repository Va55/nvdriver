// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! Decode the GP107 HS ACR firmware format and prepare a local load image.
//! Format references: Linux v6.8 Nouveau include/nvfw/{acr,fw,hs}.h,
//! nvkm/falcon/fw.c and nvkm/subdev/acr/gp102.c. This module writes host buffers.

use crate::le::{get, idx};
use core::ops::Range;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Firmware,
    Region,
    Placement,
    Output,
}

pub struct AcrFirmware<'a> {
    pub bootloader: &'a [u8],
    pub boot_address: u32,
    non_secure_code: Range<u32>,
    secure_code: Range<u32>,
    dmem: Range<u32>,
    image: &'a [u8],
    signature_offset: usize,
    production: &'a [u8],
    debug: &'a [u8],
}

struct Container<'a> {
    header: &'a [u8],
    image: &'a [u8],
}

fn u32_at(data: &[u8], offset: usize) -> Result<u32, Error> {
    get::u32(data, offset).ok_or(Error::Firmware)
}

fn slice(data: &[u8], at: usize, size: usize) -> Result<&[u8], Error> {
    data.get(at..at.checked_add(size).ok_or(Error::Firmware)?)
        .ok_or(Error::Firmware)
}

fn container(data: &[u8], header_len: usize) -> Result<Container<'_>, Error> {
    if u32_at(data, 0)? != 0x10de
        || u32_at(data, 4)? != 1
        || u32_at(data, 8)? as usize != data.len()
    {
        return Err(Error::Firmware);
    }
    Ok(Container {
        header: slice(data, u32_at(data, 12)? as usize, header_len)?,
        image: slice(data, u32_at(data, 16)? as usize, u32_at(data, 20)? as usize)?,
    })
}

fn segment(start: u32, len: u32, image_len: usize) -> Result<Range<u32>, Error> {
    let end = start.checked_add(len).ok_or(Error::Firmware)?;
    if len == 0 || end as usize > image_len {
        return Err(Error::Firmware);
    }
    Ok(start..end)
}

impl<'a> AcrFirmware<'a> {
    pub fn parse(ucode: &'a [u8], bootloader: &'a [u8]) -> Result<Self, Error> {
        let boot = container(bootloader, 24)?;
        let code = container(ucode, 32)?;
        let load = slice(
            ucode,
            u32_at(code.header, 24)? as usize,
            u32_at(code.header, 28)? as usize,
        )?;
        let apps = u32_at(load, 16)? as usize;
        if apps != 1 || u32_at(code.header, 4)? != 16 || u32_at(code.header, 12)? != 16 {
            return Err(Error::Firmware);
        }
        let non_secure_code = segment(u32_at(load, 0)?, u32_at(load, 4)?, code.image.len())?;
        let secure_code = segment(u32_at(load, 20)?, u32_at(load, 24)?, code.image.len())?;
        let dmem = segment(u32_at(load, 8)?, u32_at(load, 12)?, code.image.len())?;
        // Reject pairwise overlap between code/data segments so that prepare_load writing the
        // region descriptor into DMEM can never land inside executable bytes. Secure code is
        // measured at its rounded start, which is the offset the hardware actually runs.
        let rounded_secure_start = secure_code
            .start
            .checked_next_multiple_of(0x100)
            .ok_or(Error::Firmware)?;
        // The secure segment is measured from its rounded start with the original byte count,
        // exactly the span `boot_descriptor` encodes (`secure_offset..secure_offset + secure_size`).
        // Keeping the unshifted `secure_code.end` here leaves the tail
        // `[secure_code.end, rounded_secure_start + len)` (and an inverted range when rounding
        // pushes the start past the original end) unchecked against the other segments.
        let secure_len = secure_code.end - secure_code.start;
        let rounded_secure = rounded_secure_start
            ..rounded_secure_start
                .checked_add(secure_len)
                .ok_or(Error::Firmware)?;
        let overlaps = |a: &Range<u32>, b: &Range<u32>| a.start < b.end && b.start < a.end;
        if overlaps(&non_secure_code, &rounded_secure)
            || overlaps(&non_secure_code, &dmem)
            || overlaps(&rounded_secure, &dmem)
        {
            return Err(Error::Firmware);
        }
        let signature = |offset| {
            let index = u32_at(ucode, u32_at(code.header, 20)? as usize)?;
            let base = u32_at(code.header, offset)?
                .checked_add(index)
                .ok_or(Error::Firmware)?;
            slice(ucode, base as usize, 16)
        };
        let signature_offset = u32_at(ucode, u32_at(code.header, 16)? as usize)? as usize;
        if signature_offset < dmem.start as usize
            || signature_offset.checked_add(16).ok_or(Error::Firmware)? > dmem.end as usize
        {
            return Err(Error::Firmware);
        }
        Ok(Self {
            bootloader: slice(
                boot.image,
                u32_at(boot.header, 8)? as usize,
                u32_at(boot.header, 12)? as usize,
            )?,
            boot_address: u32_at(boot.header, 0)?
                .checked_mul(256)
                .ok_or(Error::Firmware)?,
            non_secure_code,
            secure_code,
            dmem,
            image: code.image,
            signature_offset,
            production: signature(8)?,
            debug: signature(0)?,
        })
    }

    pub fn non_secure_code(&self) -> Range<u32> {
        self.non_secure_code.clone()
    }

    pub fn secure_code(&self) -> Range<u32> {
        self.secure_code.clone()
    }

    pub fn dmem(&self) -> Range<u32> {
        self.dmem.clone()
    }

    pub fn image_size(&self) -> usize {
        self.image.len()
    }

    /// Prepares the ACR *load* image with the actual GPU addresses. The region
    /// descriptor belongs to writable firmware data. No payload is executed
    /// until a hardware backend binds and starts the bootloader.
    pub fn prepare_load(
        &self,
        shadow: u64,
        protected: u64,
        size: u32,
        debug_device: bool,
        output: &mut [u8],
    ) -> Result<(), Error> {
        const ALIGNMENT: u64 = 0x40000;
        let end = protected
            .checked_add(u64::from(size))
            .ok_or(Error::Region)?;
        if size == 0
            || (shadow | protected | u64::from(size)) & (ALIGNMENT - 1) != 0
            || shadow.checked_add(u64::from(size)) != Some(protected)
            || end >> 8 > u64::from(u32::MAX)
        {
            return Err(Error::Region);
        }
        let offset = self.dmem.start as usize;
        let descriptor_end = offset.checked_add(0x278).ok_or(Error::Firmware)?;
        if descriptor_end > self.dmem.end as usize {
            return Err(Error::Firmware);
        }
        let fields = [
            (0x210, 1),
            (0x21c, 2),
            (0x220, (protected >> 8) as u32),
            (0x224, (end >> 8) as u32),
            (0x228, 1),
            (0x22c, 0xf),
            (0x230, 0xc),
            (0x234, 2),
            (0x238, (shadow >> 8) as u32),
        ];
        let signature_end = self.signature_offset + self.production.len();
        if fields.iter().any(|&(field, _)| {
            let start = offset + field;
            self.signature_offset < start + 4 && start < signature_end
        }) {
            return Err(Error::Firmware);
        }
        let output = self.copy_signed_image(debug_device, output)?;
        let descriptor = &mut output[offset..descriptor_end];
        for (offset, value) in fields {
            idx::put_u32(descriptor, offset, value);
        }
        Ok(())
    }
    /// Copies an unmodified ACR unload payload and installs its selected signature.
    pub fn prepare_unload(&self, debug_device: bool, output: &mut [u8]) -> Result<(), Error> {
        self.copy_signed_image(debug_device, output).map(|_| ())
    }

    fn copy_signed_image<'b>(
        &self,
        debug_device: bool,
        output: &'b mut [u8],
    ) -> Result<&'b mut [u8], Error> {
        let output = output.get_mut(..self.image.len()).ok_or(Error::Output)?;
        idx::copy(output, self.image);
        let signature = if debug_device {
            self.debug
        } else {
            self.production
        };
        idx::copy(
            &mut output[self.signature_offset..self.signature_offset + signature.len()],
            signature,
        );
        Ok(output)
    }

    /// Packed v1 Falcon bootloader DMEM record, interpreted by the signed
    /// bootloader. The two DMA addresses use the bound GPU virtual address space.
    pub fn boot_descriptor(&self, image_address: u64, output: &mut [u8; 76]) -> Result<(), Error> {
        if image_address & 0xff != 0 {
            return Err(Error::Placement);
        }
        // The whole image window must stay inside the u64 address space; the per-field DMA
        // additions below only cover dmem.start, not the image top.
        image_address
            .checked_add(self.image_size() as u64)
            .ok_or(Error::Placement)?;
        let data_address = image_address
            .checked_add(u64::from(self.dmem.start))
            .ok_or(Error::Placement)?;
        let secure_offset = self
            .secure_code
            .start
            .checked_next_multiple_of(0x100)
            .ok_or(Error::Firmware)?;
        let secure_size = self.secure_code.end - self.secure_code.start;
        // The boot descriptor uses the rounded offset with the original byte
        // count. The ROM range check alone does not cover that encoded span.
        if secure_offset
            .checked_add(secure_size)
            .is_none_or(|end| end as usize > self.image_size())
        {
            return Err(Error::Firmware);
        }
        idx::zero(output);
        for (offset, value) in [
            (32, 1),
            (36, image_address as u32),
            (40, (image_address >> 32) as u32),
            (44, self.non_secure_code.start),
            (48, self.non_secure_code.end - self.non_secure_code.start),
            (52, secure_offset),
            (56, secure_size),
            (64, data_address as u32),
            (68, (data_address >> 32) as u32),
            (72, self.dmem.end - self.dmem.start),
        ] {
            idx::put_u32(output, offset, value);
        }
        Ok(())
    }
}

/// The two graphics processors GP107 asks SEC2 to bootstrap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphicsFalcon {
    Fecs,
    Gpccs,
}

impl GraphicsFalcon {
    fn id(self) -> u32 {
        match self {
            Self::Fecs => 2,
            Self::Gpccs => 3,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootstrapReplyError {
    UnexpectedReply,
    Firmware(u32),
}

/// The GP107 SEC2 queue owns the lifetime of this sequence ID. The command
/// requests a reset and an interrupt on completion. Wire format reference:
/// Nouveau Linux v6.8 include/nvfw/sec2.h and nvkm/falcon/cmdq.c.
pub fn bootstrap_command(falcon: GraphicsFalcon, sequence: u8) -> [u8; 16] {
    let mut command = [0; 16];
    idx::copy(&mut command[..4], &[8, 16, 3, sequence]);
    idx::put_u32(&mut command, 12, falcon.id());
    command
}

/// A reply is accepted only for the outstanding sequence and requested Falcon.
pub fn check_bootstrap_reply(
    reply: &[u8],
    falcon: GraphicsFalcon,
    sequence: u8,
) -> Result<(), BootstrapReplyError> {
    let bad = BootstrapReplyError::UnexpectedReply;
    if reply.len() != 16
        || reply[0] != 8
        || reply[1] != 16
        || reply[3] != sequence
        || reply[4] != 0
        || u32_at(reply, 12).map_err(|_| bad)? != falcon.id()
    {
        return Err(bad);
    }
    match u32_at(reply, 8).map_err(|_| bad)? {
        0 => Ok(()),
        status => Err(BootstrapReplyError::Firmware(status)),
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec;

    /// Builds minimal valid GP107 ACR containers.
    ///
    /// Bootloader (64 bytes):
    ///   [0..24] container header: vendor=0x10de, v1, total=64,
    ///           hdr_off=24, img_off=48, img_len=16
    ///   [24..48] boot header: page=0x10 (-> boot_address=0x1000),
    ///            bl_off=0, bl_len=16
    ///   [48..64] boot image content (0xAA x16)
    ///
    /// Ucode (124 header region + 2048 image = 2172 bytes):
    ///   [0..24]   container header: vendor=0x10de, v1, total=2172,
    ///             hdr_off=24, img_off=124, img_len=2048
    ///   [24..56]  code header: ch[0]=108 (dbg_sig_base), ch[4]=16,
    ///             ch[8]=92 (prod_sig_base), ch[12]=16, ch[16]=84 (so_ptr),
    ///             ch[20]=88 (idx_ptr), ch[24]=56 (load_off), ch[28]=28 (load_len)
    ///   [56..84]  load descriptor: ns=[0,512), dmem=[512,1536), apps=1,
    ///             secure=[1536,2048)
    ///   [84..88]  signature_offset = 1000  (inside dmem 512..1536)
    ///   [88..92]  index = 0
    ///   [92..108] production signature (0xBB x16)
    ///   [108..124] debug signature (0xCC x16)
    ///   [124..2172] code image: byte[i] = i & 0xff
    fn fixture() -> (std::vec::Vec<u8>, std::vec::Vec<u8>) {
        const UC_IMG: usize = 2048;
        const UC_TOTAL: usize = 124 + UC_IMG;

        let mut bl = vec![0u8; 64];
        bl[0..4].copy_from_slice(&0x10deu32.to_le_bytes());
        bl[4..8].copy_from_slice(&1u32.to_le_bytes());
        bl[8..12].copy_from_slice(&64u32.to_le_bytes());
        bl[12..16].copy_from_slice(&24u32.to_le_bytes());
        bl[16..20].copy_from_slice(&48u32.to_le_bytes());
        bl[20..24].copy_from_slice(&16u32.to_le_bytes());
        bl[24..28].copy_from_slice(&0x10u32.to_le_bytes());
        bl[32..36].copy_from_slice(&0u32.to_le_bytes());
        bl[36..40].copy_from_slice(&16u32.to_le_bytes());
        bl[48..].fill(0xAA);

        let mut uc = vec![0u8; UC_TOTAL];
        uc[0..4].copy_from_slice(&0x10deu32.to_le_bytes());
        uc[4..8].copy_from_slice(&1u32.to_le_bytes());
        uc[8..12].copy_from_slice(&(UC_TOTAL as u32).to_le_bytes());
        uc[12..16].copy_from_slice(&24u32.to_le_bytes());
        uc[16..20].copy_from_slice(&124u32.to_le_bytes());
        uc[20..24].copy_from_slice(&(UC_IMG as u32).to_le_bytes());
        // code header (32 bytes at offset 24)
        uc[24..28].copy_from_slice(&108u32.to_le_bytes());
        uc[28..32].copy_from_slice(&16u32.to_le_bytes());
        uc[32..36].copy_from_slice(&92u32.to_le_bytes());
        uc[36..40].copy_from_slice(&16u32.to_le_bytes());
        uc[40..44].copy_from_slice(&84u32.to_le_bytes());
        uc[44..48].copy_from_slice(&88u32.to_le_bytes());
        uc[48..52].copy_from_slice(&56u32.to_le_bytes());
        uc[52..56].copy_from_slice(&28u32.to_le_bytes());
        // load descriptor (28 bytes at offset 56)
        uc[56..60].copy_from_slice(&0u32.to_le_bytes());
        uc[60..64].copy_from_slice(&512u32.to_le_bytes());
        uc[64..68].copy_from_slice(&512u32.to_le_bytes());
        uc[68..72].copy_from_slice(&1024u32.to_le_bytes());
        uc[72..76].copy_from_slice(&1u32.to_le_bytes());
        uc[76..80].copy_from_slice(&1536u32.to_le_bytes());
        uc[80..84].copy_from_slice(&512u32.to_le_bytes());
        // signature_offset (inside dmem 512..1536: 1000+16=1016<=1536)
        uc[84..88].copy_from_slice(&1000u32.to_le_bytes());
        // index = 0
        uc[88..92].copy_from_slice(&0u32.to_le_bytes());
        uc[92..108].fill(0xBB);
        uc[108..124].fill(0xCC);
        for (i, b) in uc[124..].iter_mut().enumerate() {
            *b = (i & 0xff) as u8;
        }
        (uc, bl)
    }

    // ------------------------------------------------------------------ 1
    /// Container header magic must be 0x10de; both containers are checked.
    #[test]
    fn parse_rejects_wrong_container_vendor() {
        let (mut uc, bl) = fixture();
        uc[0] = 0xAD;
        uc[1] = 0xDE;
        assert_eq!(AcrFirmware::parse(&uc, &bl).err(), Some(Error::Firmware));

        let (uc, mut bl) = fixture();
        bl[0] = 0x00;
        bl[1] = 0x00;
        assert_eq!(AcrFirmware::parse(&uc, &bl).err(), Some(Error::Firmware));
    }

    // ------------------------------------------------------------------ 2
    /// A segment whose declared end exceeds the image buffer is rejected.
    #[test]
    fn parse_rejects_segment_exceeding_image() {
        // ns_code len at uc[60..64] = 512; widen to 9999 so 0+9999 > UC_IMG(2048)
        let (mut uc, bl) = fixture();
        uc[60..64].copy_from_slice(&9999u32.to_le_bytes());
        assert_eq!(AcrFirmware::parse(&uc, &bl).err(), Some(Error::Firmware));
    }

    // ------------------------------------------------------------------ 3
    /// signature_offset must lie within the dmem range [dmem.start, dmem.end-16].
    #[test]
    fn parse_rejects_signature_outside_dmem() {
        // Place it after dmem.end (1536): uc[84..88] is signature_offset
        let (mut uc, bl) = fixture();
        uc[84..88].copy_from_slice(&2000u32.to_le_bytes());
        assert_eq!(AcrFirmware::parse(&uc, &bl).err(), Some(Error::Firmware));

        // Place it before dmem.start (512)
        let (mut uc, bl) = fixture();
        uc[84..88].copy_from_slice(&511u32.to_le_bytes());
        assert_eq!(AcrFirmware::parse(&uc, &bl).err(), Some(Error::Firmware));
    }

    // ------------------------------------------------------------------ 4
    /// prepare_load rejects a region that violates alignment or geometry.
    #[test]
    fn prepare_load_rejects_unaligned_region() {
        let (uc, bl) = fixture();
        let fw = AcrFirmware::parse(&uc, &bl).expect("fixture must parse");
        let mut out = vec![0u8; fw.image_size()];
        assert_eq!(
            fw.prepare_load(0x1234, 0x41234, 0x40000, false, &mut out),
            Err(Error::Region),
            "shadow not 0x40000-aligned"
        );
        assert_eq!(
            fw.prepare_load(0, 0x40000, 0x1234, false, &mut out),
            Err(Error::Region),
            "size not 0x40000-aligned"
        );
        assert_eq!(
            fw.prepare_load(0, 0x80000, 0x40000, false, &mut out),
            Err(Error::Region),
            "shadow + size != protected"
        );
        assert_eq!(
            fw.prepare_load(0, 0, 0, false, &mut out),
            Err(Error::Region),
            "size == 0"
        );
    }

    // ------------------------------------------------------------------ 5
    /// prepare_load installs the region descriptor and production signature.
    #[test]
    fn prepare_load_writes_the_region_descriptor() {
        let (uc, bl) = fixture();
        let fw = AcrFirmware::parse(&uc, &bl).expect("fixture must parse");
        let shadow: u64 = 0;
        let protected: u64 = 0x40000;
        let size: u32 = 0x40000;
        let mut out = vec![0u8; fw.image_size()];
        fw.prepare_load(shadow, protected, size, false, &mut out)
            .expect("aligned region must be accepted");
        let base = fw.dmem().start as usize; // 512
        let field = |off: usize| -> u32 {
            u32::from_le_bytes(out[base + off..base + off + 4].try_into().unwrap())
        };
        assert_eq!(field(0x210), 1, "app count at dmem+0x210");
        assert_eq!(field(0x21c), 2, "version at dmem+0x21c");
        assert_eq!(
            field(0x220),
            (protected >> 8) as u32,
            "protected>>8 at dmem+0x220"
        );
        assert_eq!(
            field(0x224),
            ((protected + u64::from(size)) >> 8) as u32,
            "end>>8 at dmem+0x224"
        );
        assert_eq!(
            field(0x238),
            (shadow >> 8) as u32,
            "shadow>>8 at dmem+0x238"
        );
        // Production signature (0xBB) placed at signature_offset = 1000
        assert_eq!(
            &out[1000..1016],
            &[0xBBu8; 16],
            "production signature in output"
        );
        // Debug bytes must NOT appear at the signature position
        assert!(
            !out[1000..1016].contains(&0xCC),
            "debug signature must not overwrite production in non-debug mode"
        );
    }

    // ------------------------------------------------------------------ 6
    /// boot_descriptor encodes the correct fields and rejects misalignment.
    #[test]
    fn boot_descriptor_encodes_the_image_window() {
        let (uc, bl) = fixture();
        let fw = AcrFirmware::parse(&uc, &bl).expect("fixture must parse");
        let mut desc = [0u8; 76];
        assert_eq!(
            fw.boot_descriptor(0x1001, &mut desc),
            Err(Error::Placement),
            "image_address must be 256-byte aligned"
        );
        let addr: u64 = 0x1000;
        fw.boot_descriptor(addr, &mut desc)
            .expect("aligned address must be accepted");
        let w = |off: usize| -> u32 { u32::from_le_bytes(desc[off..off + 4].try_into().unwrap()) };
        assert_eq!(w(32), 1, "app count = 1 at byte offset 32");
        assert_eq!(w(36), addr as u32, "image_address low");
        assert_eq!(w(40), (addr >> 32) as u32, "image_address high");
        assert_eq!(w(44), fw.non_secure_code().start, "ns_code start");
        assert_eq!(
            w(48),
            fw.non_secure_code().end - fw.non_secure_code().start,
            "ns_code size"
        );
        assert_eq!(w(52), 1536, "secure_offset (already 256-aligned)");
        assert_eq!(
            w(56),
            fw.secure_code().end - fw.secure_code().start,
            "secure_size"
        );
        assert_eq!(w(64), 0x1200, "data_address low = addr + dmem.start");
        assert_eq!(w(68), 0, "data_address high");
        assert_eq!(
            w(72),
            fw.dmem().end - fw.dmem().start,
            "dmem size at offset 72"
        );
    }

    // ------------------------------------------------------------------ original
    #[test]
    fn gp107_sec2_checks_falcon_sequence_and_status() {
        for (falcon, id) in [(GraphicsFalcon::Fecs, 2), (GraphicsFalcon::Gpccs, 3)] {
            assert_eq!(
                bootstrap_command(falcon, 11),
                [8, 16, 3, 11, 0, 0, 0, 0, 0, 0, 0, 0, id, 0, 0, 0]
            );
            let mut reply = [8, 16, 0, 11, 0, 0, 0, 0, 0, 0, 0, 0, id, 0, 0, 0];
            assert_eq!(check_bootstrap_reply(&reply, falcon, 11), Ok(()));
            assert_eq!(
                check_bootstrap_reply(&reply, falcon, 12),
                Err(BootstrapReplyError::UnexpectedReply)
            );
            reply[8] = 5;
            assert_eq!(
                check_bootstrap_reply(&reply, falcon, 11),
                Err(BootstrapReplyError::Firmware(5))
            );
            reply[12] ^= 1;
            assert_eq!(
                check_bootstrap_reply(&reply, falcon, 11),
                Err(BootstrapReplyError::UnexpectedReply)
            );
        }
    }

    // ------------------------------------------------------------------------ 7
    /// parse rejects overlapping non_secure_code and dmem segments.
    #[test]
    fn parse_rejects_overlapping_non_secure_code_and_dmem() {
        let (mut uc, bl) = fixture();
        // Expand non_secure_code length so it overlaps dmem (512..1536).
        // load[4] is at uc[60..64]; change len from 512 to 1536 → non_secure 0..1536
        uc[60..64].copy_from_slice(&1536u32.to_le_bytes());
        // non_secure=0..1536 overlaps dmem=512..1536 → must reject
        assert_eq!(
            AcrFirmware::parse(&uc, &bl).err(),
            Some(Error::Firmware),
            "pairwise overlap between non_secure_code and dmem must be rejected"
        );
    }

    // ------------------------------------------------------------------------ 8
    /// prepare_load rejects a dmem too short for the full v1 region descriptor (0x278).
    #[test]
    fn prepare_load_rejects_dmem_shorter_than_descriptor_v1() {
        let (mut uc, bl) = fixture();
        // Shrink dmem len from 1024 to 576 → dmem = 512..1088 (0x240 bytes)
        // load[12] is at uc[68..72]
        uc[68..72].copy_from_slice(&576u32.to_le_bytes());
        // Move secure_code.start to avoid overlap: start=1200 len=256 → 1200..1456 (inside 2048)
        // load[20] is at uc[76..80]; load[24] is at uc[80..84]
        uc[76..80].copy_from_slice(&1200u32.to_le_bytes());
        uc[80..84].copy_from_slice(&256u32.to_le_bytes());
        // Move signature_offset to fit in the smaller dmem (must be in 512..1088)
        // signature_offset is at uc[84..88] (read via code.header[16]=84)
        uc[84..88].copy_from_slice(&600u32.to_le_bytes());
        // Move prod/debug sig bases to fit: code.header[8]=92 → prod index at uc[92]
        // code.header[0]=108 → debug index at uc[108]
        // With index=0: base=92 for prod, base=108 for debug. uc[92..108] = prod, uc[108..124] = debug.
        // These are within header area (before image starts at 124). OK, but let me leave as-is.
        let fw = AcrFirmware::parse(&uc, &bl).expect("fixture must parse with 576-byte dmem");
        let mut out = vec![0u8; fw.image_size()];
        // dmem = 512..1088; descriptor_end = 512 + 0x278 = 1144 > 1088 → reject
        assert_eq!(
            fw.prepare_load(0, 0x40000, 0x40000, false, &mut out).err(),
            Some(Error::Firmware),
            "dmem shorter than 0x278 v1 descriptor must be rejected"
        );
    }

    // ------------------------------------------------------------------------ 9
    /// boot_descriptor rejects when image_address + image_size() overflows u64.
    #[test]
    fn boot_descriptor_rejects_image_span_overflow() {
        let (uc, bl) = fixture();
        let fw = AcrFirmware::parse(&uc, &bl).expect("fixture must parse");
        let mut desc = [0u8; 76];
        // dmem.start = 512 (0x200); data_address = 0xffff_ffff_ffff_fc00 + 0x200 = no overflow.
        // But image_size() = 2048 (0x800); image_address + 0x800 overflows.
        assert_eq!(
            fw.boot_descriptor(0xffff_ffff_ffff_fc00, &mut desc).err(),
            Some(Error::Placement),
            "image_address + image_size() overflowing u64 must be rejected"
        );
    }

    // ------------------------------------------------------------------------ 10
    /// parse rejects when the rounded secure segment (start rounded up to 0x100, measured with
    /// its original length as `boot_descriptor` encodes it) spills into dmem even though the
    /// unshifted end (`secure_code.end`) alone would not overlap it.
    #[test]
    fn parse_rejects_rounded_secure_tail_overlapping_dmem() {
        let (mut uc, bl) = fixture();
        uc[60..64].copy_from_slice(&384u32.to_le_bytes()); // non_secure = 0..384
        uc[64..68].copy_from_slice(&900u32.to_le_bytes()); // dmem start 900
        uc[68..72].copy_from_slice(&500u32.to_le_bytes()); // dmem 900..1400
        uc[76..80].copy_from_slice(&384u32.to_le_bytes()); // secure start 384 -> rounded 512
        uc[80..84].copy_from_slice(&512u32.to_le_bytes()); // secure len 512 -> measured 512..1024
        uc[84..88].copy_from_slice(&1000u32.to_le_bytes()); // signature inside dmem (1000+16<=1400)
                                                            // secure_code.end = 896 does not reach dmem (900..), but the measured tail [896, 1024) does.
        assert_eq!(
            AcrFirmware::parse(&uc, &bl).err(),
            Some(Error::Firmware),
            "rounded secure tail [secure_code.end, rounded_start + len) overlapping dmem must be rejected"
        );
    }

    // ------------------------------------------------------------------------ 11
    /// The measured rounded span ending exactly at dmem.start is still accepted: the boundary is
    /// tight, not over-tightened into rejecting merely-adjacent segments.
    #[test]
    fn parse_accepts_rounded_secure_exactly_adjacent_to_dmem() {
        let (mut uc, bl) = fixture();
        uc[60..64].copy_from_slice(&384u32.to_le_bytes()); // non_secure = 0..384
        uc[64..68].copy_from_slice(&1024u32.to_le_bytes()); // dmem start 1024
        uc[68..72].copy_from_slice(&400u32.to_le_bytes()); // dmem 1024..1424
        uc[76..80].copy_from_slice(&384u32.to_le_bytes()); // secure start 384 -> rounded 512
        uc[80..84].copy_from_slice(&512u32.to_le_bytes()); // secure len 512 -> measured 512..1024
        uc[84..88].copy_from_slice(&1100u32.to_le_bytes()); // signature inside dmem (1100+16<=1424)
        assert!(
            AcrFirmware::parse(&uc, &bl).is_ok(),
            "rounded secure ending exactly at dmem.start (1024) must not count as overlap"
        );
    }
}
