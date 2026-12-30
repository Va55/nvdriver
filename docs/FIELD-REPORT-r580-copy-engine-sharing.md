# R580 copy-engine sharing on Quadro RTX 6000 and RTX 4090

The Quadro exposes five logical copy engines under both drivers. The
physical masks differ on CE0 and CE1, while the capability words differ
on CE3 and CE4. Checking the engine count, a single CE or consistency
within one driver misses this difference. The RTX 4090 provides a control
case where all four mappings and all four capability words agree.

## Measurement

[O] NVIDIA 580.178.04 open ran on Debian 6.12.122 cloud with temporary
persistence.

NVDRIVER hardware execution used integration build `7dc44250` with its
580.178.04 interface on Debian 6.12.122 standard with hwmon.

Each run started on a fresh guest boot with one GPU passed through via VFIO.
The measurements cover one board of each model.

All four captures used the same read-only `tools/probe_engine_caps.py` from
#3966 at `c5a37280`, with `--capture` under an external timeout.
Its SHA-256 was
`8419dbdbb870f1b5b8eebd1b59a609a9e3ffe517608ef6ecb15366e4f73b1843`.
After the repository's live-test checks, collect the JSON on each driver
separately. Preserve both the numeric engine ID and the CE index.

1. Read the engine list and query `GET_ENGINE_CLASSLIST` (`0x20800124`)
   per engine. Compare the class IDs in returned order.
2. Read `CE_GET_ALL_CAPS` (`0x20802a0a`, 136 bytes). The 64-bit present
   mask starts at byte 128. CE index *i* uses two bytes at offset *2i*.
3. For each advertised CE, query `CE_GET_CAPS_V2` (`0x20802a03`) with
   selectors `9 + i` and `0x40 + i`. Record each status and compare
   bytes 4–5 of successful replies with the aggregate. Check bytes 6–7
   against the input `a5 5a`.

   On stock and measured build `7dc44250`, expect both selectors to
   succeed and retain `a5 5a`. On this checkout, the GSP handler
   `ce_get_caps_v2_gsp` in `src/nvidia/kernel/gsp_route.rs` returns
   `ST_NOT_SUPPORTED` for `0x40 + i` and clears bytes 4–7. For a
   successful `9 + i` query it returns the aggregate pair in bytes 4–5
   and clears bytes 6–7 to `00 00`.
4. Query `CE_GET_CE_PCE_MASK` (`0x20802a02`) with selector `9 + i`.
   The second 32-bit word is the physical copy-engine mask. Two engines
   overlap if the bitwise AND of their masks is nonzero.

## Observed replies

All queried CEs returned success. On each driver both V2 selectors
matched that driver's aggregate and preserved both trailing bytes. The
per-engine class lists agreed across drivers for all nine TU102 engines
and all ten AD102 engines. This comparison excludes the device-wide list.

The tables show hexadecimal physical masks and capability **bytes in wire
order**. For example, `ea 03` decodes to the little-endian word `0x03ea`.

### Quadro RTX 6000, TU102 (10de:1e30)

Both present masks were `0x1f`.

| CE | Engine ID | Stock mask | NVDRIVER mask | Stock bytes | NVDRIVER bytes |
|---|---|---|---|---|---|
| 0 | 9 | 0x02 | 0x01 | e3 03 | e3 03 |
| 1 | 10 | 0x08 | 0x01 | e3 03 | e3 03 |
| 2 | 11 | 0x04 | 0x04 | e4 03 | e4 03 |
| 3 | 12 | 0x08 | 0x08 | ea 03 | e8 03 |
| 4 | 13 | 0x02 | 0x02 | f2 03 | e0 03 |

Stock pairs CE0 with CE4 and CE1 with CE3. NVDRIVER pairs CE0 with
CE1. In both runs, the shared flag agrees with whether another engine
overlaps the mask. A local check of that invariant passes on both.

### RTX 4090, AD102 (10de:2684)

Both present masks were `0x0f`. The complete JSON reports were identical.

| CE | Engine ID | Stock mask | NVDRIVER mask | Stock bytes | NVDRIVER bytes |
|---|---|---|---|---|---|
| 0 | 9 | 0x20 | 0x20 | e3 03 | e3 03 |
| 1 | 10 | 0x10 | 0x10 | e3 03 | e3 03 |
| 2 | 11 | 0x10 | 0x10 | e2 03 | e2 03 |
| 3 | 12 | 0x20 | 0x20 | e2 03 | e2 03 |

## Implications for a driver change

[A] Using `RM_TO_UVM` in `src/nvidia/src/uvm/interface_dispatch.rs`,
the TU102 CE3 difference is `SHARED` (`0x02`). CE4 differs by `SHARED`
and `NVLINK_P2P` (`0x12` combined). CE4 has the same physical mask in
both captures. The overlap comparison explains only the shared bit.
The NVLink capability bit alone cannot establish peer connectivity.
No peer transfer was attempted.

A regression check should compare the identities of sharing partners
as well as flags. A prospective fix needs independent evidence for the
engine assignments and the NVLink bit. These observations do not establish
a register programming sequence or a universal mapping for TU102.
