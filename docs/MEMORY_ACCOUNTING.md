# VRAM memory accounting

How `nvidia_rs` accounts for video memory differs between the GSP-RM
(Turing/Ampere/Ada and newer) and legacy pre-GSP
(Maxwell/Pascal/Volta) paths. This document explains the three numbers operators see, where
they come from, and why reserved amounts differ from the stock NVIDIA
driver. No mechanism below changes physical VRAM: every reservation is
driver-internal accounting for page tables, runlists and kernel-side
pools, never a hardware reservation or protection mechanism.

## Terminology

- **Physical capacity** — the board's installed framebuffer size
  (e.g. 4 GiB on the RTX A400). NVML `memory.total` is the
  *reported available* capacity and may sit slightly below the
  installed size (4094 MiB on the A400). It is identical under the
  stock driver and `nvidia_rs` on the same board, **unless an
  effective `vram_limit_mb` / `vram_limit_mb_map` clamp is
  configured** or the board runs with ECC enabled: the clamp caps the
  reported totals (`RAM_SIZE` is published from the effective capped
  size on both the GSP and legacy paths), and ECC can make NVML
  report below the installed capacity as well. The comparisons below
  assume neither applies.
- **Driver reservations** — memory the driver keeps for itself
  (page tables, dummy pages, runlists, GSP-RM bookkeeping, the
  kernel-side pool). Reported as NVML `memory.reserved`.
- **Application-visible memory** — what CUDA reports as
  `totalGlobalMem` / `cudaMemGetInfo().total`. This equals
  `memory.total - memory.reserved` under both drivers, again for the
  reported (possibly clamped) totals.

## GSP-RM path (e.g. RTX A400, GA107)

The framebuffer size comes from GSP-RM's own static information
(`FB length`). `nvidia_rs` additionally carves a kernel-side pool from
the client heap (`plan_internal_vram_split` in `src/nvidia/src/gpu/ga10x_gsp.rs`,
called from `Ga10xMem::init` in `src/nvidia/kernel/ga10x_mem.rs`):

- `fixed` = alignment-padded GR0 global VRAM span (in descending
  `(alignment, size)` allocator order, plus initial floor-alignment padding
  if a buffer requires `> 64 MiB` alignment) + BAR1 identity page tables +
  optional 64 KiB display instance memory + 64 KiB boot/scrubber margin.
- `headroom` = `clamp(40 * gr_ctx_bytes + heap / 512, 24 MiB, 256 MiB)`
  (heuristic sizing target for GR context sets and kernel VAS small-page
  table demand, not a capacity guarantee or admission limit — the `256 MiB`
  cap means larger context sets or denser 4 KiB page-table workloads can
  still exhaust the pool earlier).
- `raw_internal` = `align_up(fixed + headroom, 2 MiB)` aligned to
  `pool_align = gr_global_max_align.clamp(2 MiB, 64 MiB).next_power_of_two()`.
- Placement: on fixed small-BAR1 GPUs, placed at `[align_up(heap_base, pool_align), bot_top)`
  when `bot_top <= bar1_usable` and the effective (`vram_limit_mb` / `vram_limit_mb_map`-clamped)
  client range still leaves `>= raw_internal` client bytes and at least `128 MiB` of
  CPU-visible BAR1 (enabling BAR1 write-combining page-table writes `pt_wc`, falling back
  to PRAMIN writes if `ioremap_wc` fails after the live BAR1 root is programmed); otherwise
  placed at the top of the client heap (`[align_down(top - raw_internal, pool_align), top)`).
  When raising `vram_limit_mb` crosses the `128 MiB` client-BAR1 threshold (e.g. `225 -> 226 MiB`
  on a 256 MiB BAR1 card), switching to bottom placement intentionally trades `[bot_floor, bot_top)`
  out of the capped client span so `pt_wc = true` stays enabled.
- The patched `FB_GET_INFO_V2` `HEAP_SIZE` index normally publishes the user
  video-memory extent `[client_base, client_last]` with that pool excluded,
  and CUDA's `totalGlobalMem` tracks it.
  - **GMCAPI exception** (`src/nvidia/kernel/gsp_route.rs`): on GMCAPI boots
    where GSP-RM's region table decodes a stock CPU-RM PMA total
    (`pma_total != 0`), `HEAP_SIZE` reports
    `max(client_extent, capped_pma_total)` (with `pma_total` capped by the
    effective `vram_limit_mb` / `vram_limit_mb_map` limit when set), so the
    kernel-side pool counts as in use rather than reducing `HEAP_SIZE`.
    `HEAP_FREE` (and `LARGEST_FREE_REGION`) still reflects only the client
    allocator over `[client_base, client_last]`, so on GMCAPI boots the
    reported `HEAP_SIZE` / CUDA `totalGlobalMem` may exceed the allocatable
    client extent.
- GSP-RM's own top-of-FB reserves can differ slightly between boots
  (WPR2 / fw-heap layout), offsetting part of the carve.

### Historical physical evidence (RTX A400, VM qualification, stock 580.196.07, prior static 128 MiB carve)

| | NVML total | NVML reserved | CUDA totalGlobalMem |
|---|---|---|---|
| stock | 4094 MiB | 328 MiB | 3766 MiB |
| nvdriver | 4094 MiB | 405 MiB | 3689 MiB |

The +77 MiB reserved delta decomposes as +128 MiB kernel-side pool
minus ~51 MiB less GSP-RM top reserve. Peak measured usage of the
kernel-side pool was ~11 MiB (llama.cpp-class workload).

## Legacy pre-GSP path (e.g. Tesla P100, GP100)

`legacy_vram_window(chip, vram_bytes)` and `legacy_board_vram_window(chip, pci_device, probed_vram_bytes, vram_bytes)` (`src/nvidia/src/mmu/vram.rs`)
applies to Maxwell and Pascal boards and reserves, for boards
>= 512 MiB:

- `min(total / 8, 512 MiB)` at the top, or the stock reserve where it was
  measured (`0x0861_0000` at 23,040 MiB on an ECC-enabled GP102 Tesla P40;
  `0x0629_0000` at 11 GiB on a GP102 GTX 1080 Ti; `0x050a_0000` at 7,680 MiB
  on an ECC-enabled GP104 Tesla P4; `0x04bf_0000` at 6 GiB, from a GP106
  P106-090; on a GM107 `0x0475_0000` at 8 GiB, `0x03cc_0000` at 4 GiB and
  `0x0365_0000` at 2 GiB), hosting the downward internal
  allocator (page tables, dummy page, runlists, GR group contexts) below a
  top guard that is capped at 48 MiB and shrinks inside the reserve when
  needed so the internal window stays at least 48 MiB wide;
- the RM user video heap ends at `video_last` (below the reserved
  region); NVML reports the reserved window size correspondingly.

On the 16 GiB Tesla P100 this is a fixed 512 MiB window (16 GiB / 8
is clamped to 512 MiB). The stock driver's RM reserves 115 MiB for
the same purpose.

### Physical evidence (Tesla P100 PCIe 16 GB, VM qualification)

| | NVML total | NVML reserved |
|---|---|---|
| stock 580.196.07 | 16384 MiB | 115 MiB |
| nvdriver | 16384 MiB | 512 MiB |

### Physical evidence (GM107: Tesla M10 die and Quadro K1200, bare metal)

CUDA total memory:

| | Tesla M10 (8 GiB a die) | Quadro K1200 (4 GiB) |
|---|---|---|
| stock 580.178.04 | 8,515,158,016 B | 4,231,266,304 B |
| nvdriver before | 8,053,063,680 B | 3,758,096,384 B |
| nvdriver now | 8,515,158,016 B | 4,231,266,304 B |

On a GeForce GTX 750 Ti (2 GiB), stock 580.178.04 answers `HEAP_SIZE` with 2,090,532,864 B;
the `total / 8` rule gives 1,879,048,192 B.

### Stock physical evidence and nvdriver window calculation (GP102: Tesla P40 24 GiB ECC-enabled and GTX 1080 Ti 11 GiB)

The GP102 reserves require the listed PCI device and a usable size that matches the measurement both before and after applying the VRAM limit.

Bare-metal stock `580.178.04` CUDA `cuDeviceTotalMem` measurements (`[O]`) compared against `legacy_board_vram_window` (`[V]` offline-verified unit tests):

| | Tesla P40 (`10de:1b38`, 23,040 MiB usable ECC) | GTX 1080 Ti (`10de:1b06`, 11,264 MiB usable) |
|---|---|---|
| stock 580.178.04 (bare-metal `[O]`) | 24,018,616,320 B (22,906 MiB free, 135 MiB reserved) | 11,707,809,792 B (11,166 MiB free, 99 MiB reserved) |
| nvdriver before (512 MiB heuristic, calculated) | 23,622,320,128 B (22,528 MiB) | 11,274,289,152 B (10,752 MiB) |
| nvdriver now (`legacy_board_vram_window`, offline `[V]`) | 24,018,616,320 B (22,906 MiB) | 11,707,809,792 B (11,166 MiB) |

### Physical evidence (GP104: Tesla P4, 8 GiB ECC-enabled, VFIO guest)

CUDA total memory (`LOCAL_MEMORY_RANGE` usable size 7,680 MiB = 8,053,063,680 B):

| | Tesla P4 (`10de:1bb3`) |
|---|---|
| stock 580.178.04 | 7,968,522,240 B (7,599 MiB) |
| nvdriver before | 7,516,192,768 B (7,168 MiB) |
| nvdriver now | 7,968,522,240 B (7,599 MiB) |

Small `vram_limit_mb` / `vram_limit_mb_map` clamps scale the reserved
region proportionally inside the clamped limit; they never enlarge it.

Volta (GV100) uses a separate window, `gv100_vram_window` / `gv100_vram_window_with_reserve`:
a configurable top-of-VRAM reservation controlled by the read-only module parameter
`v100_internal_vram_mb` (default `0` = automatic stock-aligned FB-scaled reserve
`212 MiB + FB / 512`, i.e. `276` MiB on 32 GiB matching stock 580.178.04's `273.875` MiB within
`2.125` MiB and `244` MiB on 16 GiB — see `docs/STOCK_DIVERGENCES.md` `SD-31`; explicit non-zero values are clamped to `192..1024` MiB and
rounded up to an even MiB for 2 MiB BAR1 huge-page alignment, with a 48 MiB top guard inside it),
so the Maxwell/Pascal formula above must not be applied to GV100 boards. Setting
`v100_internal_vram_mb=512` restores the historical 512 MiB layout, while
`v100_internal_vram_mb=192` trims `memory.reserved` to the 192 MiB floor; bring-up notes
`0x4957_0001` / `0x4957_0002` report the internal allocator window size excluding the 48 MiB top
guard (`effective_reserve - 48 MiB`, e.g. `233472 KiB` = `228 MiB` at `276`, `200704 KiB` =
`196 MiB` at `244`, `147456 KiB` = `144 MiB` at `192`) and bump-cursor KiB consumed at
activate/deactivate. Below a 1 GiB effective `vram_limit_mb` clamp the GV100 window ignores
`v100_internal_vram_mb` and scales proportionally (a 512 MiB effective limit reserves 160 MiB)
instead of the fixed reserve.

## Practical implications

- `cudaMemGetInfo` totals below the board size under `nvidia_rs` are
  reported reservations, not lost hardware; physical capacity is
  unchanged.
- The legacy P100 window is a fixed architectural reserve, the GSP
  carve is heap-proportional; both are driver-internal accounting.
- Operators comparing stock and `nvidia_rs` should compare
  `memory.total` (which matches when no effective VRAM clamp is
  configured) and treat the `memory.reserved` delta as the
  accounting difference documented above.
