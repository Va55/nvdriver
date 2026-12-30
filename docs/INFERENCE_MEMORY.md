# Checking GPU memory mappings during inference

When a model loads correctly but decode is slow, check the mapping of the
weight buffers. A successful large-page allocation, the host's huge-page
accounting and the GPU page-table entries answer three different questions.

## What to record

* **Local VRAM.** Record the requested page size, allocation result, GPU
  virtual address alignment, mapping offset and remaining contiguous bytes
  in each physical segment. In [`map_external`](../src/nvidia/kernel/uvm_node.rs),
  a 2 MiB leaf needs both the current GPU address and physical address aligned
  to 2 MiB, with at least 2 MiB left in that segment. An existing lower-level
  table can still force the smaller-page path. Check every arena, including
  the first one after a guard gap.
* **System memory.** Check the DMA addresses the GPU sees. For a full 2 MiB
  window without existing small or big tables, `map_external_sysmem_runs_into`
  checks [all 512 DMA addresses](../src/nvidia/src/uvm/mmu_v2.rs) for an
  aligned start and consecutive 4 KiB steps. A contiguous CPU mapping alone
  cannot establish that. Record the memory aperture and any IOMMU translation.
* **Outcome.** Report installed GPU leaf sizes and coverage where observed.
  Mark them unknown if only allocation or host counters are available.
  Record command descriptor and constant buffer placement separately from
  weight placement.

## Interpreting process-kill tests

For managed-memory teardown, a run with no Xid is inconclusive unless the
managed-memory kernel actually started before the process was killed.
In the [Quadro P400 retest (#2089)](https://github.com/nvdriver/nvdriver/issues/2089),
`master` `202f2b44` reported no Xid, but CUDA could not create a context
and no kernel launched. That run does not resolve the earlier Xid 31
observed on a build that included the #545 GP107 runtime.

## Physical observations from other execution paths

Inference with `nvidia_rs.ko` remains **`NOT_RUN`** for these workloads.
These Omega measurements do not qualify a device or establish a performance
target for this driver. In the Hopper `c24` runs the first token comes from
prefill. The decode rate covers the remaining 23 steps, and the harness
checks all 24 output IDs against its reference.

| GPU and date (UTC) | Execution path and model | Measured decode |
| --- | --- | --- |
| [H200 SXM, 2026-12-16][h200] | NVIDIA 580.196.11, Qwen3.8-27B-FP8 | `c24` 105.458 tokens/s, 23 timed steps, exact output |
| [DGX Spark GB10, 2026-12-16][gb10] | Omega VFIO, Qwen3.6-35B-A3B FP8 | Cold P1, 5.4k input, 6.05 s to first token, 52.18 tokens/s. Separate warm P1, 51.98 tokens/s |
| [H100 SXM5, 2026-12-13][h100] | NVIDIA 580.196.11, Qwen3.8-27B-FP8, earlier build | Burst B `c24` 51.271 tokens/s, 23 timed steps, exact output |

**H200.** A 4 KiB guard after a 2 MiB boundary can leave the next arena
misaligned. The [allocator][alloc] rounds local requests of
at least 2 MiB up to a 2 MiB multiple, aligns the next address and leaves
a 2 MiB gap. It tries a 2 MiB page request before falling back to the
default. It increments `hp_huge_cnt` on a successful large-page request
before the UVM bind. The [profile][profile] reports `huge_allocs=9`, so
the counter alone cannot establish GPU leaf coverage. The [run history][stages]
also records a move of launch descriptors and constant buffers from system
memory to VRAM, and changes to the compute kernels. The page-size effect
was not isolated. The earlier H100 build did not test that combination.

**GB10.** The VFIO run used shared memory. The [telemetry][telemetry] shows
`ShmemPmdMapped: 50333696 kB` for the host. It does not measure this driver's
UVM mappings. The [cold log][cold] records P1 before the next cache check
failed at 0.8878. The [warm log][warm] starts separately at 100% cache.
Keep failed preconditions in the report and separate cold and warm samples.

## Opt-in eviction on an RTX 2080

The [RTX 2080 report (#2275)](https://github.com/nvdriver/nvdriver/issues/2275)
separates eviction of idle allocations from spill on new allocations. With
`580.178.04` firmware and `620.73.04` userspace, a second program could reclaim
video memory from an idle program, whose data remained correct when it resumed.
When both programs were active, nothing moved; new allocations spilled to
system memory instead. The report covers opt-in tests and does not establish
game or daily desktop behavior.

## Offline checks and a matched comparison

From the repository root on a Linux build host, exercise the existing
alignment, fragmentation and split cases without opening a GPU.

```sh
cargo test -p nv-rs-core --lib external_2m_contiguity_and_hoisted_pte_template_match_exact
CC=clang-18 sh tools/test_kernel_unit.sh prepare_external_replace_keeps_aligned_2m_vram_leaf_without_small_table \
  prepare_external_replace_fragmented_vram_cursor_preserves_aligned_2m_and_splits_unaligned \
  external_sysmem_64k_dual_pde_2m_and_split_round_trip
```

The VRAM cases check that an aligned replacement can keep a large leaf
and that a misaligned replacement preserves the old mapping if table
allocation fails. The DMA test rejects a gap even when the endpoints match.
Check that each named test runs. A filter matching zero tests can exit successfully.

For an authorized [hardware comparison](GPU_BRINGUP_GUIDE.md), use the
[matched capture protocol](PERFORMANCE_EVIDENCE.md) on the same GPU. Hold
the checkpoint, kernels, prompt IDs, output length, cache state and buffer
placement fixed. Compare a 2 MiB-aligned mapping and one with the GPU
virtual base shifted by 4 KiB as separate workloads, each paired across
drivers. Keep the physical alignment and mapping offset unchanged. If the
shifted mapping is rejected, record the status instead of timing a retry.
Verify token IDs, record startup, time to first token and timed decode
steps, and retain fault logs through teardown.

[h200]: https://interplane.io/drakestapleton/omega-mv/blob/7d0d3eed1df8da613b0bf018739bdf6225fb7b85/docs/evidence/do-h2h-h200-tile-sm90-20261216/summary.log
[alloc]: https://interplane.io/drakestapleton/omega-mv/blob/7d0d3eed1df8da613b0bf018739bdf6225fb7b85/gpu/nvidia/hopper/context.om
[profile]: https://interplane.io/drakestapleton/omega-mv/blob/7d0d3eed1df8da613b0bf018739bdf6225fb7b85/docs/evidence/do-h2h-h200-tile-sm90-20261216/om-c24-prof.stdout
[stages]: https://interplane.io/drakestapleton/omega-mv/blob/7d0d3eed1df8da613b0bf018739bdf6225fb7b85/docs/evidence/do-h2h-h200-tile-sm90-20261216/RECEIPT.md
[gb10]: https://interplane.io/drakestapleton/omega-mv/blob/9883af43a196fa3110c3fe6016d8dfc38292e7c7/docs/evidence/spark-gb10-q36-fp8-h2h-20261216/RECEIPT.md
[telemetry]: https://interplane.io/drakestapleton/omega-mv/blob/9883af43a196fa3110c3fe6016d8dfc38292e7c7/docs/evidence/spark-gb10-q36-fp8-h2h-20261216/telemetry.txt
[cold]: https://interplane.io/drakestapleton/omega-mv/blob/9883af43a196fa3110c3fe6016d8dfc38292e7c7/docs/evidence/spark-gb10-q36-fp8-h2h-20261216/sbs_cold_arm.log
[warm]: https://interplane.io/drakestapleton/omega-mv/blob/9883af43a196fa3110c3fe6016d8dfc38292e7c7/docs/evidence/spark-gb10-q36-fp8-h2h-20261216/sbs_warm_arm.log
[h100]: https://interplane.io/drakestapleton/omega-mv/blob/99d506dfa75504d5b02a46a6866d966ec3db4fb8/docs/evidence/do-h2h-h100-vllm-sglang/results-h2h-vllm/summary.log
