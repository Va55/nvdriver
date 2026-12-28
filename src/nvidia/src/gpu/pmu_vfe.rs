//! GV100 PERF VFE_LOAD request encoding.

/// Encodes the 20-byte GV100 PERF VFE load or unload request. Stock 580.178.04
/// `_nv050799rm` submits unit 0x13, function 0x02 with `bLoad` at byte 0x10.
/// The FBQ transport supplies its own status preset.
pub const fn build_gv100_vfe_load_rpc(load: bool) -> [u8; 0x14] {
    let mut rpc = [0; 0x14];
    rpc[1] = 0x13;
    rpc[2] = 0x02;
    rpc[0x10] = load as u8;
    rpc
}

/// Match the startup LOAD before the transport fills in its header.
pub fn is_gv100_vfe_load(request: &[u8]) -> bool {
    crate::le::idx::eq(request, &build_gv100_vfe_load_rpc(true))
}

#[cfg(test)]
mod tests {
    use super::build_gv100_vfe_load_rpc;

    #[test]
    fn gv100_vfe_load_and_unload_match_stock_request_bytes() {
        // RM pre-submit header and the two archived GV100 payloads.
        assert_eq!(
            build_gv100_vfe_load_rpc(true),
            [0, 0x13, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0]
        );
        assert_eq!(
            build_gv100_vfe_load_rpc(false),
            [0, 0x13, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );
    }
}
