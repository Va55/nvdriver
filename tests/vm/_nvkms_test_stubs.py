"""Shared C macro stubs and extraction helpers for standalone NVKMS host fixtures."""

ZERO_EDID_SYNC_LIMITS_STUB = (
    "#define nv_rs_nvkms_edid_sync_limits(buf, len, out) "
    "((void)(buf), (void)(len), memset((out), 0, 16), (u8)0)"
)


def extract_c_block(text: str, start: str) -> str:
    """Return a top-level C struct or enum definition from `start` through `};`."""
    at = text.index(start)
    return text[at:text.index("\n};", at) + 3]


def extract_client_and_color_defines(source: str) -> str:
    """Return the NV_RS_KMS_CLIENT_* and NV_RS_KMS_OUTPUT_COLOR_AT #defines."""
    return "\n".join(
        line
        for line in source.splitlines()
        if line.startswith(("#define NV_RS_KMS_CLIENT_", "#define NV_RS_KMS_OUTPUT_COLOR_AT"))
    )
