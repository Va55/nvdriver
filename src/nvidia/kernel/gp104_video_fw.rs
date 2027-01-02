// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! GP104 (`chip HAL 0x1f`, arch `0x130`) video-engine firmware validation and
//! clock-gating helpers for `OBJBSP` (`NVDEC0`, `0xc2b0`) and dual `OBJMSENC0/1` (`0xc2b7`).
//!
//! Standalone, pure-I/O groundwork for Milestone 3 GP104 video bring-up (not yet wired
//! into `adapter_start.rs` or `rmapi_engine.rs`). Reuses
//! `firmware_pack::{Pack, Gp104NvdecHsBundle, Gp104Nvenc}`, `nvdec_gp104`,
//! `video_falcon`, `bar0_poll::read32_checked`, and `clock_gating::ChipTable::Gp104`
//! (`_nv046984rm` for `0x8_4000`, `_nv046424rm` for `0x1c_8000`/`0x1c_c000`).
//!
//! Note: `nvdec_gp104::load_clock_gating` currently calls the GV100-default
//! `clock_gating::load_blcg`/`load_slcg`; [`load_video_clock_gating`] explicitly selects
//! `ChipTable::Gp104` and tracks `*blcg_loaded` with immediate rollback on SLCG failure.

use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::{
    bar0_poll::read32_checked,
    clock_gating::{self, ChipTable, Inputs as ClockGatingInputs, Services as ClockGatingServices},
    firmware_pack::{self, Gp104NvdecHsBundle, Gp104Nvenc, NvdecHsBundleError, Pack, Record},
    gp104_nvenc::{GP104_NVENC0_CG_TABLE, GP104_NVENC1_CG_TABLE},
    nvdec_gp104::{
        Gp104NvdecLsSelection, GP104_NVDEC_LS_ALT_IMAGE, GP104_NVDEC_LS_ALT_LAYOUT,
        GP104_NVDEC_LS_PRIMARY_IMAGE, GP104_NVDEC_LS_PRIMARY_LAYOUT, GP104_NVDEC_LS_SIGNATURE,
    },
    nvdec_hs_run::NVDEC_TABLE,
    registers::RegisterIo,
    video_falcon::{VideoEngine, FALCON_SCTL, FALCON_SCTL_LSMODE},
};

/// Pascal GP10x architecture ID (`NV_PMC_BOOT_0_ARCHITECTURE_GP100`).
pub const GP104_ARCH_ID: u32 = 0x130;
/// Exact decoded byte length of the GP104 WPR1 NVDEC LS signature (`0x114_75e0`).
pub const GP104_NVDEC_LS_SIG_BYTES: u32 = 192;

/// Fail-closed validation errors for GP104 video records in `gp104-runtime.fw`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gp104VideoFwError {
    Pack(firmware_pack::Error),
    MissingNvdecLsRecord(u32),
    InvalidNvdecLsRecord(u32),
    NvdecHsBundle(NvdecHsBundleError),
    MissingNvencRecords,
}

/// Validated direct WPR1 LS records for GP104 `NVDEC0` (`0x114_7148`/`0x114_7118` or
/// `0x114_7160`/`0x114_7130`, plus shared 192-byte signature `0x114_75e0`).
#[derive(Clone, Copy)]
pub struct Gp104NvdecLsRecords<'a> {
    pub image: Record<'a>,
    pub layout: Record<'a>,
    pub signature: Record<'a>,
}

impl<'a> Gp104NvdecLsRecords<'a> {
    /// Validates `sel` against the two stock GP104 LS descriptor pairs (`_nv046969rm` /
    /// `_nv046956rm`) and resolves their direct records plus the uncompressed 192-byte
    /// shared signature (`0x114_75e0`).
    pub fn select(pack: Pack<'a>, sel: Gp104NvdecLsSelection) -> Result<Self, Gp104VideoFwError> {
        let valid_pair = matches!(
            (sel.slot_3d8, sel.image_descriptor, sel.layout_descriptor),
            (true, GP104_NVDEC_LS_ALT_IMAGE, GP104_NVDEC_LS_ALT_LAYOUT)
                | (
                    false,
                    GP104_NVDEC_LS_PRIMARY_IMAGE,
                    GP104_NVDEC_LS_PRIMARY_LAYOUT
                )
        );
        if !valid_pair {
            return Err(Gp104VideoFwError::InvalidNvdecLsRecord(
                sel.image_descriptor,
            ));
        }
        if sel.signature_descriptor != GP104_NVDEC_LS_SIGNATURE {
            return Err(Gp104VideoFwError::InvalidNvdecLsRecord(
                sel.signature_descriptor,
            ));
        }
        let image = select_direct(pack, sel.image_descriptor)?;
        let layout = select_direct(pack, sel.layout_descriptor)?;
        let signature = select_direct(pack, sel.signature_descriptor)?;
        if (signature.header.flags & 1) != 0
            || signature.header.decoded_size != GP104_NVDEC_LS_SIG_BYTES
        {
            return Err(Gp104VideoFwError::InvalidNvdecLsRecord(
                sel.signature_descriptor,
            ));
        }
        Ok(Self {
            image,
            layout,
            signature,
        })
    }
}

/// Resolves a direct (non-bundled, non-tagged, non-empty) record by descriptor address.
pub fn select_direct<'a>(pack: Pack<'a>, descriptor: u32) -> Result<Record<'a>, Gp104VideoFwError> {
    let rec = pack
        .descriptor(descriptor)
        .ok_or(Gp104VideoFwError::MissingNvdecLsRecord(descriptor))?;
    if rec.bundle != 0 || rec.tag != 0 || rec.header.decoded_size == 0 || rec.stored.is_empty() {
        return Err(Gp104VideoFwError::InvalidNvdecLsRecord(descriptor));
    }
    Ok(rec)
}

/// Complete validated GP104 video firmware set from `gp104-runtime.fw`.
///
/// Holds 11 `Record<'a>` values by value; keep kernel stack-frame budgets (<= 1,024 bytes) in
/// mind when returning or storing this struct directly in deep call chains.
#[derive(Clone, Copy)]
pub struct Gp104VideoFirmware<'a> {
    pub nvdec_ls: Gp104NvdecLsRecords<'a>,
    pub nvdec_hs: Gp104NvdecHsBundle<'a>,
    pub nvenc: Gp104Nvenc<'a>,
}

impl<'a> Gp104VideoFirmware<'a> {
    /// Parses `bytes` as a firmware pack and validates all GP104 video records.
    pub fn parse(bytes: &'a [u8], sel: Gp104NvdecLsSelection) -> Result<Self, Gp104VideoFwError> {
        Self::from_pack(Pack::parse(bytes).map_err(Gp104VideoFwError::Pack)?, sel)
    }

    /// Validates direct WPR1 NVDEC LS records, the 6-record NVDEC HS bundle (`0x114_6f18`),
    /// and the shared non-LS NVENC records (`0x114_aca0`/`0x114_add8`).
    pub fn from_pack(pack: Pack<'a>, sel: Gp104NvdecLsSelection) -> Result<Self, Gp104VideoFwError> {
        let nvdec_ls = Gp104NvdecLsRecords::select(pack, sel)?;
        let nvdec_hs = pack
            .gp104_nvdec_hs_bundle()
            .map_err(Gp104VideoFwError::NvdecHsBundle)?;
        if nvdec_hs.image.stored.is_empty() {
            return Err(Gp104VideoFwError::NvdecHsBundle(
                NvdecHsBundleError::MissingTag(nvdec_hs.image.tag),
            ));
        }
        if nvdec_hs.layout.stored.is_empty() {
            return Err(Gp104VideoFwError::NvdecHsBundle(
                NvdecHsBundleError::MissingTag(nvdec_hs.layout.tag),
            ));
        }
        let nvenc =
            Gp104Nvenc::non_light_secure(pack, 0).ok_or(Gp104VideoFwError::MissingNvencRecords)?;
        if nvenc.image.stored.is_empty() || nvenc.segments.stored.is_empty() {
            return Err(Gp104VideoFwError::MissingNvencRecords);
        }
        Ok(Self {
            nvdec_ls,
            nvdec_hs,
            nvenc,
        })
    }
}

/// Checks `FALCON_SCTL.LSMODE` for GP104 `NVDEC0` (`0x8_4240`), failing closed on PRI faults
/// and PCIe bus loss (`read32_checked`).
pub fn check_nvdec_ls_ready<R: RegisterIo>(io: &mut R) -> Result<bool, NvStatus> {
    let reg = VideoEngine::Nvdec0.base_for_arch(GP104_ARCH_ID) + FALCON_SCTL;
    Ok((read32_checked(io, reg)? & FALCON_SCTL_LSMODE) != 0)
}

/// Loads GP104 (`ChipTable::Gp104`) BLCG then SLCG for one of the three single-entry GP104
/// video tables (`NVDEC_TABLE = 0x8_4000`, `GP104_NVENC0_CG_TABLE = 0x1c_8000`,
/// `GP104_NVENC1_CG_TABLE = 0x1c_c000`; `_nv046984rm` / `_nv046424rm`).
///
/// Rejects any other `table` with `INVALID_ARGUMENT` before issuing MMIO or feature calls, so
/// multi-entry BLCG tables cannot partially commit and SLCG-only tables cannot falsely clear
/// `*blcg_loaded`. Callers must maintain a dedicated `blcg_loaded` flag per engine/table.
/// Skips latching `*blcg_loaded` when `child_11d8.byte_183` suppressed BLCG writes. If SLCG
/// fails while `*blcg_loaded` is `true`, immediately rolls back BLCG via `clear_blcg_for`
/// while the engine is still out of reset and keeps `*blcg_loaded = true` only if rollback
/// itself fails. Because each accepted BLCG table has one entry, a `load_blcg_for` error writes
/// no BLCG register and leaves `*blcg_loaded` intact (note: `clock_gating::load_blcg_for`
/// records the feature state prior to `write32`).
pub fn load_video_clock_gating<S: ClockGatingServices>(
    io: &mut S,
    inputs: ClockGatingInputs,
    table: u32,
    blcg_loaded: &mut bool,
) -> Result<(), NvStatus> {
    if !matches!(
        table,
        NVDEC_TABLE | GP104_NVENC0_CG_TABLE | GP104_NVENC1_CG_TABLE
    ) {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let blcg_suppressed = inputs
        .gpu_22c8
        .and_then(|o| o.child_11d8)
        .is_some_and(|c| c.byte_183);
    clock_gating::load_blcg_for(io, ChipTable::Gp104, inputs, table)?;
    if !blcg_suppressed {
        *blcg_loaded = true;
    }
    if let Err(err) = clock_gating::load_slcg_for(io, ChipTable::Gp104, inputs, table) {
        if *blcg_loaded && clock_gating::clear_blcg_for(io, ChipTable::Gp104, table).is_ok() {
            *blcg_loaded = false;
        }
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_rs_core::gpu::{
        clock_gating::{Child11d8, Object22c8, FEATURE_BLCG, FEATURE_SLCG},
        firmware_pack::{GP104_NVDEC_HS_BUNDLE, GP104_NVDEC_HS_ENTRIES, MAGIC, VERSION},
    };
    use nv_rs_core::le;
    use nv_rs_core::rmapi::status::{INVALID_ARGUMENT, INVALID_STATE};
    use std::collections::BTreeMap;
    use std::vec::Vec;

    struct Row { desc: u32, bundle: u32, tag: u32, dec: u32, flags: u32, stored: Vec<u8> }

    fn build_pack(rows: &[Row]) -> Vec<u8> {
        let mut out = vec![0u8; 48 + 64 * rows.len()];
        le::idx::copy(&mut out[..8], &MAGIC);
        le::idx::put_u32(&mut out, 8, VERSION);
        le::idx::put_u32(&mut out, 12, rows.len() as u32);
        for (i, r) in rows.iter().enumerate() {
            let off = out.len();
            out.extend_from_slice(&r.stored);
            let b = 48 + 64 * i;
            for (k, v) in [(0, r.desc), (4, r.bundle), (8, r.tag), (12, r.dec), (16, r.stored.len() as u32), (20, r.flags), (24, off as u32)] {
                le::idx::put_u32(&mut out, b + k, v);
            }
        }
        out
    }

    fn full_rows() -> Vec<Row> {
        let mut rows = vec![
            Row { desc: GP104_NVDEC_LS_ALT_IMAGE, bundle: 0, tag: 0, dec: 230_144, flags: 0xb, stored: vec![1; 4] },
            Row { desc: GP104_NVDEC_LS_ALT_LAYOUT, bundle: 0, tag: 0, dec: 364, flags: 0xb, stored: vec![2; 4] },
            Row { desc: GP104_NVDEC_LS_PRIMARY_IMAGE, bundle: 0, tag: 0, dec: 230_144, flags: 0xb, stored: vec![3; 4] },
            Row { desc: GP104_NVDEC_LS_PRIMARY_LAYOUT, bundle: 0, tag: 0, dec: 364, flags: 0xb, stored: vec![4; 4] },
            Row { desc: GP104_NVDEC_LS_SIGNATURE, bundle: 0, tag: 0, dec: 192, flags: 0x2, stored: vec![5; 192] },
            Row { desc: 0x114_aca0, bundle: 0, tag: 0, dec: 110_336, flags: 0xb, stored: vec![6; 4] },
            Row { desc: 0x114_add8, bundle: 0, tag: 0, dec: 236, flags: 0xb, stored: vec![7; 4] },
        ];
        for e in GP104_NVDEC_HS_ENTRIES {
            let n = if (e.flags & 1) == 0 { e.decoded_size as usize } else { 4 };
            rows.push(Row { desc: e.descriptor, bundle: GP104_NVDEC_HS_BUNDLE, tag: e.tag, dec: e.decoded_size, flags: e.flags, stored: vec![0xaa; n] });
        }
        rows
    }

    const fn sel(slot_3d8: bool) -> Gp104NvdecLsSelection {
        let (image_descriptor, layout_descriptor) = if slot_3d8 {
            (GP104_NVDEC_LS_ALT_IMAGE, GP104_NVDEC_LS_ALT_LAYOUT)
        } else {
            (GP104_NVDEC_LS_PRIMARY_IMAGE, GP104_NVDEC_LS_PRIMARY_LAYOUT)
        };
        Gp104NvdecLsSelection { slot_3d8, image_descriptor, layout_descriptor, signature_descriptor: GP104_NVDEC_LS_SIGNATURE }
    }

    const CG_NORMAL: ClockGatingInputs = ClockGatingInputs { gpu_22c8: None, gpu_6d41: false };
    const CG_SUPPRESS_BLCG: ClockGatingInputs = ClockGatingInputs {
        gpu_22c8: Some(Object22c8 {
            ptr_11c0: false, byte_269: false, byte_280: false,
            child_11d8: Some(Child11d8 { byte_183: true, byte_184: false, byte_189: false, byte_18b: false }),
        }),
        gpu_6d41: false,
    };

    #[derive(Default)]
    struct MockIo {
        regs: BTreeMap<u32, u32>,
        reads: Vec<u32>,
        writes: Vec<(u32, u32)>,
        feature_state_val: u32,
        features: Vec<(u32, u32, bool)>,
        fail_read: Option<NvStatus>,
        fail_writes: Vec<(u32, Option<u32>, NvStatus)>,
    }

    impl RegisterIo for MockIo {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            self.reads.push(offset);
            if let Some(err) = self.fail_read { return Err(err); }
            Ok(*self.regs.get(&offset).unwrap_or(&0))
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            if let Some(&(_, _, err)) = self.fail_writes.iter().find(|&&(r, v, _)| r == offset && v.is_none_or(|x| x == value)) {
                return Err(err);
            }
            self.writes.push((offset, value));
            self.regs.insert(offset, value);
            Ok(())
        }
    }

    impl ClockGatingServices for MockIo {
        fn feature_state(&mut self, _: u32, _: u32) -> Result<u32, NvStatus> { Ok(self.feature_state_val) }
        fn record_feature(&mut self, feat: u32, desc: u32, on: bool) -> Result<(), NvStatus> {
            self.features.push((feat, desc, on));
            Ok(())
        }
        fn graphics_select(&mut self) -> Result<(), NvStatus> { Ok(()) }
        fn graphics_write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> { Ok(()) }
        fn nv042890(&mut self) -> Result<bool, NvStatus> { Ok(false) }
        fn nv042924(&mut self) -> Result<(), NvStatus> { Ok(()) }
        fn nv042925(&mut self) -> Result<(), NvStatus> { Ok(()) }
        fn child_slot_118(&mut self, _: bool) -> Result<(), NvStatus> { Ok(()) }
        fn child_slot_178(&mut self, _: u32) -> Result<bool, NvStatus> { Ok(false) }
        fn graphics_slot_c78(&mut self) -> Result<u32, NvStatus> { Ok(0) }
        fn graphics_slot_1038(&mut self) -> Result<(), NvStatus> { Ok(()) }
    }

    #[test]
    fn firmware_parse_validates_alt_and_primary_ls_pairs() {
        let pack = build_pack(&full_rows());
        let alt = Gp104VideoFirmware::parse(&pack, sel(true)).unwrap();
        assert_eq!((alt.nvdec_ls.image.descriptor, alt.nvdec_ls.layout.descriptor, alt.nvdec_ls.signature.descriptor),
            (GP104_NVDEC_LS_ALT_IMAGE, GP104_NVDEC_LS_ALT_LAYOUT, GP104_NVDEC_LS_SIGNATURE));
        assert_eq!((alt.nvenc.image.descriptor, alt.nvenc.segments.descriptor), (0x114_aca0, 0x114_add8));
        assert_eq!(alt.nvdec_hs.image.bundle, GP104_NVDEC_HS_BUNDLE);

        let pri = Gp104VideoFirmware::parse(&pack, sel(false)).unwrap();
        assert_eq!((pri.nvdec_ls.image.descriptor, pri.nvdec_ls.layout.descriptor),
            (GP104_NVDEC_LS_PRIMARY_IMAGE, GP104_NVDEC_LS_PRIMARY_LAYOUT));
        assert_eq!(Gp104VideoFirmware::parse(&[0u8; 4], sel(true)).err(),
            Some(Gp104VideoFwError::Pack(firmware_pack::Error::Truncated)));
    }

    #[test]
    fn firmware_parse_rejects_invalid_ls_pairs_and_direct_records() {
        let pack = build_pack(&full_rows());
        for (bad_sel, desc) in [
            (Gp104NvdecLsSelection { slot_3d8: true, ..sel(false) }, GP104_NVDEC_LS_PRIMARY_IMAGE),
            (Gp104NvdecLsSelection { layout_descriptor: GP104_NVDEC_LS_PRIMARY_LAYOUT, ..sel(true) }, GP104_NVDEC_LS_ALT_IMAGE),
            (Gp104NvdecLsSelection { signature_descriptor: 0x114_7610, ..sel(true) }, 0x114_7610),
        ] {
            assert_eq!(Gp104VideoFirmware::parse(&pack, bad_sel).err(), Some(Gp104VideoFwError::InvalidNvdecLsRecord(desc)));
        }

        let mut missing = full_rows();
        missing.retain(|r| r.desc != GP104_NVDEC_LS_PRIMARY_LAYOUT);
        assert_eq!(Gp104VideoFirmware::parse(&build_pack(&missing), sel(false)).err(),
            Some(Gp104VideoFwError::MissingNvdecLsRecord(GP104_NVDEC_LS_PRIMARY_LAYOUT)));

        let mut bundled = full_rows();
        bundled.iter_mut().find(|r| r.desc == GP104_NVDEC_LS_ALT_IMAGE).unwrap().bundle = 1;
        assert_eq!(select_direct(Pack::parse(&build_pack(&bundled)).unwrap(), GP104_NVDEC_LS_ALT_IMAGE).err(),
            Some(Gp104VideoFwError::InvalidNvdecLsRecord(GP104_NVDEC_LS_ALT_IMAGE)));

        let mut tagged = full_rows();
        tagged.iter_mut().find(|r| r.desc == GP104_NVDEC_LS_ALT_LAYOUT).unwrap().tag = 1;
        assert_eq!(select_direct(Pack::parse(&build_pack(&tagged)).unwrap(), GP104_NVDEC_LS_ALT_LAYOUT).err(),
            Some(Gp104VideoFwError::InvalidNvdecLsRecord(GP104_NVDEC_LS_ALT_LAYOUT)));

        let mut zero_dec = full_rows();
        zero_dec.iter_mut().find(|r| r.desc == GP104_NVDEC_LS_ALT_IMAGE).unwrap().dec = 0;
        assert_eq!(select_direct(Pack::parse(&build_pack(&zero_dec)).unwrap(), GP104_NVDEC_LS_ALT_IMAGE).err(),
            Some(Gp104VideoFwError::InvalidNvdecLsRecord(GP104_NVDEC_LS_ALT_IMAGE)));

        let mut empty_stored = full_rows();
        empty_stored.iter_mut().find(|r| r.desc == GP104_NVDEC_LS_ALT_IMAGE).unwrap().stored.clear();
        assert_eq!(select_direct(Pack::parse(&build_pack(&empty_stored)).unwrap(), GP104_NVDEC_LS_ALT_IMAGE).err(),
            Some(Gp104VideoFwError::InvalidNvdecLsRecord(GP104_NVDEC_LS_ALT_IMAGE)));

        let mut compressed_sig = full_rows();
        compressed_sig.iter_mut().find(|r| r.desc == GP104_NVDEC_LS_SIGNATURE).unwrap().flags = 0xb;
        assert_eq!(Gp104VideoFirmware::parse(&build_pack(&compressed_sig), sel(true)).err(),
            Some(Gp104VideoFwError::InvalidNvdecLsRecord(GP104_NVDEC_LS_SIGNATURE)));

        let mut wrong_sig_sz = full_rows();
        let sig = wrong_sig_sz.iter_mut().find(|r| r.desc == GP104_NVDEC_LS_SIGNATURE).unwrap();
        sig.dec = 196;
        sig.stored = vec![5; 196];
        assert_eq!(Gp104VideoFirmware::parse(&build_pack(&wrong_sig_sz), sel(true)).err(),
            Some(Gp104VideoFwError::InvalidNvdecLsRecord(GP104_NVDEC_LS_SIGNATURE)));
    }

    #[test]
    fn firmware_parse_rejects_missing_or_invalid_hs_bundle_and_nvenc() {
        let mut no_hs = full_rows();
        no_hs.retain(|r| r.bundle != GP104_NVDEC_HS_BUNDLE);
        assert_eq!(Gp104VideoFirmware::parse(&build_pack(&no_hs), sel(true)).err(),
            Some(Gp104VideoFwError::NvdecHsBundle(NvdecHsBundleError::MissingTag(0x23))));

        let mut bad_hs = full_rows();
        bad_hs.iter_mut().find(|r| r.bundle == GP104_NVDEC_HS_BUNDLE && r.tag == 0x23).unwrap().desc = 0x114_ffff;
        assert_eq!(Gp104VideoFirmware::parse(&build_pack(&bad_hs), sel(true)).err(),
            Some(Gp104VideoFwError::NvdecHsBundle(NvdecHsBundleError::DescriptorMismatch { tag: 0x23, expected: 0x114_b318, actual: 0x114_ffff })));

        let mut empty_hs_image = full_rows();
        empty_hs_image
            .iter_mut()
            .find(|r| r.bundle == GP104_NVDEC_HS_BUNDLE && r.tag == 0x23)
            .unwrap()
            .stored
            .clear();
        assert_eq!(
            Gp104VideoFirmware::parse(&build_pack(&empty_hs_image), sel(true)).err(),
            Some(Gp104VideoFwError::NvdecHsBundle(NvdecHsBundleError::MissingTag(0x23)))
        );

        let mut empty_hs_layout = full_rows();
        empty_hs_layout
            .iter_mut()
            .find(|r| r.bundle == GP104_NVDEC_HS_BUNDLE && r.tag == 0x18)
            .unwrap()
            .stored
            .clear();
        assert_eq!(
            Gp104VideoFirmware::parse(&build_pack(&empty_hs_layout), sel(true)).err(),
            Some(Gp104VideoFwError::NvdecHsBundle(NvdecHsBundleError::MissingTag(0x18)))
        );

        let mut no_enc = full_rows();
        no_enc.retain(|r| r.desc != 0x114_aca0);
        assert_eq!(Gp104VideoFirmware::parse(&build_pack(&no_enc), sel(true)).err(),
            Some(Gp104VideoFwError::MissingNvencRecords));

        let mut bad_enc_sz = full_rows();
        bad_enc_sz.iter_mut().find(|r| r.desc == 0x114_add8).unwrap().dec = 240;
        assert_eq!(Gp104VideoFirmware::parse(&build_pack(&bad_enc_sz), sel(true)).err(),
            Some(Gp104VideoFwError::MissingNvencRecords));

        let mut empty_enc = full_rows();
        empty_enc.iter_mut().find(|r| r.desc == 0x114_aca0).unwrap().stored.clear();
        assert_eq!(Gp104VideoFirmware::parse(&build_pack(&empty_enc), sel(true)).err(),
            Some(Gp104VideoFwError::MissingNvencRecords));
    }

    #[test]
    fn check_nvdec_ls_ready_classifies_lsmode_and_pri_faults() {
        let mut io = MockIo::default();
        for (val, expected) in [
            (FALCON_SCTL_LSMODE, Ok(true)),
            (0, Ok(false)),
            (0xbadf_5044, Err(INVALID_STATE)),
            (u32::MAX, Err(INVALID_STATE)),
        ] {
            io.regs.insert(0x8_4240, val);
            assert_eq!(check_nvdec_ls_ready(&mut io), expected);
        }
        io.fail_read = Some(INVALID_ARGUMENT);
        assert_eq!(check_nvdec_ls_ready(&mut io), Err(INVALID_ARGUMENT));
        assert!(io.reads.iter().all(|&r| r == 0x8_4240) && io.writes.is_empty());
    }

    #[test]
    fn load_video_clock_gating_normal_suppressed_and_invalid_tables() {
        for (table, desc, blcg, slcg) in [
            (NVDEC_TABLE, 0x8f99_e100, (0x8_5320, 0x42), [
                (0x8_4134, 0x2_0008), (0x8_5324, 0), (0x8_5328, 0x3fff),
                (0x8_532c, 0x80_0000), (0x8_5330, 0xffff_000e), (0x8_4674, 0),
            ]),
            (GP104_NVENC0_CG_TABLE, 0xe97b_6c00, (0x1c_8f20, 0xc042), [
                (0x1c_8134, 0x2_0008), (0x1c_8874, 0), (0x1c_8f24, 0),
                (0x1c_9200, u32::MAX), (0x1c_9204, u32::MAX), (0x1c_9208, u32::MAX),
            ]),
            (GP104_NVENC1_CG_TABLE, 0xe97b_6c00, (0x1c_cf20, 0xc042), [
                (0x1c_c134, 0x2_0008), (0x1c_c874, 0), (0x1c_cf24, 0),
                (0x1c_d200, u32::MAX), (0x1c_d204, u32::MAX), (0x1c_d208, u32::MAX),
            ]),
        ] {
            let mut io = MockIo::default();
            let mut loaded = false;
            load_video_clock_gating(&mut io, CG_NORMAL, table, &mut loaded).unwrap();
            assert!(loaded);
            let mut expected = vec![blcg];
            expected.extend_from_slice(&slcg);
            assert_eq!(io.writes, expected);
            assert_eq!(io.features, vec![(FEATURE_BLCG, desc, true), (FEATURE_SLCG, desc, true)]);
        }

        // feature_state == 1 writes BLCG = 0 and SLCG disable values without calling record_feature(SLCG).
        let mut io = MockIo { feature_state_val: 1, ..Default::default() };
        let mut loaded = false;
        load_video_clock_gating(&mut io, CG_NORMAL, NVDEC_TABLE, &mut loaded).unwrap();
        assert!(loaded);
        assert_eq!(io.writes[0], (0x8_5320, 0));
        assert_eq!(io.writes[1], (0x8_4134, 0x3_fffe));
        assert_eq!(io.features, vec![(FEATURE_BLCG, 0x8f99_e100, false)]);

        // Suppressed BLCG skips BLCG write and latch, even if SLCG fails.
        let mut io = MockIo::default();
        let mut loaded = false;
        load_video_clock_gating(&mut io, CG_SUPPRESS_BLCG, NVDEC_TABLE, &mut loaded).unwrap();
        assert!(!loaded && !io.writes.iter().any(|w| w.0 == 0x8_5320) && io.writes.len() == 6);
        io.writes.clear();
        io.fail_writes = vec![(0x8_4134, None, INVALID_STATE)];
        assert_eq!(load_video_clock_gating(&mut io, CG_SUPPRESS_BLCG, NVDEC_TABLE, &mut loaded), Err(INVALID_STATE));
        assert!(!loaded && io.writes.is_empty());

        // Non-video tables (unlisted, GV100-only NVENC2 0x1d_0000, multi-entry, SLCG-only) rejected.
        assert!(clock_gating::blcg_table_for(ChipTable::Gp104, 0x1d_0000).is_empty());
        let mut io = MockIo::default();
        let mut pre_latched = true;
        for bad in [0x99_9000, 0x1d_0000, 0x10_0000, 0x10_c000] {
            assert_eq!(load_video_clock_gating(&mut io, CG_NORMAL, bad, &mut pre_latched), Err(INVALID_ARGUMENT));
        }
        assert!(pre_latched && io.writes.is_empty() && io.features.is_empty());
    }

    #[test]
    fn load_video_clock_gating_blcg_fail_and_slcg_rollback_paths() {
        // BLCG write failure leaves `loaded = false` and never attempts SLCG.
        let mut io = MockIo { fail_writes: vec![(0x8_5320, None, INVALID_ARGUMENT)], ..Default::default() };
        let mut nvdec_loaded = false;
        assert_eq!(load_video_clock_gating(&mut io, CG_NORMAL, NVDEC_TABLE, &mut nvdec_loaded), Err(INVALID_ARGUMENT));
        assert!(!nvdec_loaded && io.writes.is_empty());

        // Mid-table SLCG failure with rollback Ok zeroes BLCG and clears `loaded`.
        let mut io = MockIo { fail_writes: vec![(0x8_5324, None, INVALID_STATE)], ..Default::default() };
        assert_eq!(load_video_clock_gating(&mut io, CG_NORMAL, NVDEC_TABLE, &mut nvdec_loaded), Err(INVALID_STATE));
        assert!(!nvdec_loaded && io.writes == vec![(0x8_5320, 0x42), (0x8_4134, 0x2_0008), (0x8_5320, 0)]);

        // SLCG failure with rollback Err keeps per-engine `loaded = true` and preserves the SLCG error.
        let mut io = MockIo {
            fail_writes: vec![(0x1c_8134, None, INVALID_ARGUMENT), (0x1c_8f20, Some(0), INVALID_STATE)],
            ..Default::default()
        };
        let mut nvenc0_loaded = false;
        assert_eq!(load_video_clock_gating(&mut io, CG_NORMAL, GP104_NVENC0_CG_TABLE, &mut nvenc0_loaded), Err(INVALID_ARGUMENT));
        assert!(nvenc0_loaded && io.writes == vec![(0x1c_8f20, 0xc042)]);

        // Pre-latched per-engine `loaded = true` with suppressed BLCG still rolls back BLCG on SLCG failure.
        let mut io = MockIo { fail_writes: vec![(0x8_4134, None, INVALID_STATE)], ..Default::default() };
        let mut prior_nvdec_loaded = true;
        assert_eq!(load_video_clock_gating(&mut io, CG_SUPPRESS_BLCG, NVDEC_TABLE, &mut prior_nvdec_loaded), Err(INVALID_STATE));
        assert!(!prior_nvdec_loaded && io.writes == vec![(0x8_5320, 0)]);
    }
}
