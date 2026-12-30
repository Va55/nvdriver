//! Client-handle fields embedded in RM allocation and control parameters.
//!
//! A VF guest names RM clients in its own namespace. Before its request reaches GSP-RM in the
//! PF namespace, every client handle has to be translated: the top-level `hClient`, an object or
//! parent handle that names the client itself, and the fields listed here. Offsets follow the
//! 580.178.04 SDK structures. Each row carries the parameter size of the stock class or
//! exported-method table (`resources.rs`, `rmapi::control_table`), and the tests check every row
//! against those tables. The stock CPU-RM forwards these controls to GSP-RM unchanged (for example
//! `_nv058148rm` jumps to the generic forwarder), so GSP-RM resolves the embedded handles in the
//! namespace of the submitter. Controls that carry user pointers never reach GSP-RM flat and are
//! not listed.

use nv_rs_abi::NvStatus;

/// The most client handles one parameter block carries.
pub const MAX_FIELDS: usize = 2;

/// The offsets of the client handles of one parameter block, never more than [`MAX_FIELDS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientFields(&'static [usize]);

impl ClientFields {
    pub const EMPTY: Self = Self(&[]);

    pub const fn new(fields: &'static [usize]) -> Self {
        assert!(
            fields.len() <= MAX_FIELDS,
            "more client handles than MAX_FIELDS"
        );
        Self(fields)
    }
}

/// One class or control with client handles: its id, stock parameter size and handle offsets.
pub struct FieldRow {
    pub id: u32,
    pub size: usize,
    pub fields: ClientFields,
}

const fn row(id: u32, size: usize, fields: &'static [usize]) -> FieldRow {
    FieldRow {
        id,
        size,
        fields: ClientFields::new(fields),
    }
}

pub static ALLOC_ROWS: [FieldRow; 8] = [
    // NV0005_ALLOC_PARAMETERS: hParentClient.
    row(0x05, 24, &[0x00]),
    row(0x78, 24, &[0x00]),
    row(0x79, 24, &[0x00]),
    row(0x7e, 24, &[0x00]),
    // NV0080_ALLOC_PARAMETERS: hClientShare, hTargetClient.
    row(0x80, 56, &[0x04, 0x08]),
    // NV83DE_ALLOC_PARAMETERS: hDebuggerClient_Obsolete, hAppClient.
    row(0x83de, 12, &[0x00, 0x04]),
    // NVB2CC_ALLOC_PARAMETERS: hClientTarget.
    row(0xb2cc, 8, &[0x00]),
    // NV_UVM_CHANNEL_RETAINER_ALLOC_PARAMS: hClient.
    row(0xc574, 8, &[0x00]),
];

pub static CONTROL_ROWS: [FieldRow; 9] = [
    // NV2080_CTRL_GPU_PROMOTE_CTX_PARAMS: hClient, hChanClient.
    row(0x2080_012b, 560, &[0x04, 0x0c]),
    // NV2080_CTRL_GPU_EVICT_CTX_PARAMS: hClient, hChanClient.
    row(0x2080_012c, 20, &[0x04, 0x0c]),
    // NV2080_CTRL_GPU_INITIALIZE_CTX_PARAMS: hClient, hChanClient.
    row(0x2080_012d, 56, &[0x04, 0x0c]),
    // NV2080_CTRL_GPU_MIGRATABLE_OPS_PARAMS: hClientTarget.
    row(0x2080_01a6, 1832, &[0x00]),
    // NV2080_CTRL_GR_CTXSW_ZCULL_MODE_PARAMS: hShareClient.
    row(0x2080_1205, 16, &[0x04]),
    // NV2080_CTRL_GR_CTXSW_ZCULL_BIND_PARAMS: hClient.
    row(0x2080_1208, 24, &[0x00]),
    // NV2080_CTRL_GR_CTXSW_PM_BIND_PARAMS: hClient.
    row(0x2080_1209, 40, &[0x00]),
    // NV2080_CTRL_GR_CTXSW_PREEMPTION_BIND_PARAMS: hClient after flags.
    row(0x2080_1211, 112, &[0x04]),
    // NV2080_CTRL_FIFO_UPDATE_CHANNEL_INFO_PARAMS: hClient.
    row(0x2080_1116, 32, &[0x00]),
];

fn fields(rows: &[FieldRow], id: u32) -> ClientFields {
    rows.iter()
        .find(|row| row.id == id)
        .map_or(ClientFields::EMPTY, |row| row.fields)
}

/// The client-handle fields of the allocation parameters of `class`.
pub fn alloc_fields(class: u32) -> ClientFields {
    fields(&ALLOC_ROWS, class)
}

/// The client-handle fields of the parameters of control `cmd`.
pub fn control_fields(cmd: u32) -> ClientFields {
    fields(&CONTROL_ROWS, cmd)
}

impl ClientFields {
    /// Rewrites every listed nonzero handle of `params` through `map`, or changes nothing. `map`
    /// runs once per handle and every handle is mapped before the first write, so a refused
    /// handle leaves `params` as it was. A field past the end of a shorter block is absent.
    pub fn rewrite(
        self,
        params: &mut [u8],
        mut map: impl FnMut(u32) -> Result<u32, NvStatus>,
    ) -> Result<(), NvStatus> {
        let mut staged = [None; MAX_FIELDS];
        for (slot, &off) in staged.iter_mut().zip(self.0) {
            let Some(handle) = crate::le::get::u32(params, off) else {
                continue;
            };
            if handle != 0 {
                *slot = Some((off, map(handle)?));
            }
        }
        for (off, handle) in staged.into_iter().flatten() {
            crate::le::idx::put_u32(params, off, handle);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::{gsp_pointer_controls::forwards_flat, gsp_rpc::GspAbiVersion};
    use crate::rmapi::control_table::METHODS;

    fn word(p: &[u8], off: usize) -> u32 {
        u32::from_le_bytes(p[off..off + 4].try_into().unwrap())
    }

    fn fits(row: &FieldRow) -> bool {
        !row.fields.0.is_empty() && row.fields.0.iter().all(|off| off + 4 <= row.size)
    }

    #[test]
    fn every_control_row_is_a_flat_stock_control_whose_fields_fit() {
        for row in &CONTROL_ROWS {
            let stock = METHODS.iter().find(|m| m.id == row.id);
            assert_eq!(
                stock.map(|m| m.param_size as usize),
                Some(row.size),
                "{:#x}",
                row.id
            );
            assert!(fits(row), "{:#x}", row.id);
            for abi in [GspAbiVersion::R580, GspAbiVersion::R620] {
                assert!(forwards_flat(abi, row.id), "{:#x}", row.id);
            }
            assert_eq!(control_fields(row.id), row.fields);
        }
        assert_eq!(
            control_fields(0x2080_012d),
            ClientFields::new(&[0x04, 0x0c])
        );
    }

    #[test]
    fn every_alloc_row_is_a_stock_class_whose_fields_fit() {
        for row in &ALLOC_ROWS {
            let stock = crate::resources::lookup(row.id).map(|d| d.parameter_size as usize);
            assert_eq!(stock, Some(row.size), "{:#x}", row.id);
            assert!(fits(row), "{:#x}", row.id);
            assert_eq!(alloc_fields(row.id), row.fields);
        }
    }

    #[test]
    fn rewrites_only_listed_nonzero_handles_mapping_each_once() {
        let mut p = [0u8; 56];
        p[4..8].copy_from_slice(&7u32.to_le_bytes());
        p[0x0c..0x10].copy_from_slice(&7u32.to_le_bytes());
        let mut calls = 0;
        let map = |h| {
            calls += 1;
            Ok(h + 100)
        };
        assert_eq!(alloc_fields(0x80).rewrite(&mut p, map), Ok(()));
        assert_eq!(calls, 1);
        assert_eq!((word(&p, 4), word(&p, 8), word(&p, 0x0c)), (107, 0, 7));
    }

    #[test]
    fn a_refusal_after_an_accepted_handle_changes_nothing() {
        let mut p = [0u8; 12];
        p[0] = 1;
        p[4] = 2;
        let mut calls = 0;
        let map = |h| {
            calls += 1;
            if calls == 1 {
                Ok(h + 4)
            } else {
                Err(NvStatus(0x23))
            }
        };
        assert_eq!(
            alloc_fields(0x83de).rewrite(&mut p, map),
            Err(NvStatus(0x23))
        );
        assert_eq!((word(&p, 0), word(&p, 4)), (1, 2));
        let mut short = [1u8, 0, 0, 0];
        assert_eq!(
            alloc_fields(0x83de).rewrite(&mut short, |h| Ok(h + 1)),
            Ok(())
        );
        assert_eq!(short, [2, 0, 0, 0]);
    }

    #[test]
    #[should_panic(expected = "more client handles than MAX_FIELDS")]
    fn more_fields_than_the_rewrite_stages_cannot_be_built() {
        let _ = ClientFields::new(&[0, 4, 8]);
    }

    #[test]
    fn offsets_near_usize_max_are_absent() {
        let mut p = [1u8; 16];
        assert_eq!(
            ClientFields::new(&[usize::MAX - 1, usize::MAX]).rewrite(&mut p, |_| Ok(9)),
            Ok(())
        );
        assert_eq!(p, [1; 16]);
    }
}
