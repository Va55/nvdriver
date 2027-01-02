# Ending the GPU work of every program through GSP-RM

What `/sys/kernel/debug/nvidia_rs/<bdf>/end_programs` rests on.

## GSP-RM (`gsp_tu10x`, 620.73.04, static analysis; addresses of that image)

`0x00802008` `NV0080_CTRL_CMD_INTERNAL_FIFO_RC_AND_PERMANENTLY_DISABLE_CHANNELS`, 804 bytes: the number of clients, then
200 client handles (`ctrl0080internal.h`).

- Handler `0x46c9be8` calls `0x46c6ca0` for every channel of each client: error recovery `0x4c9c5e0` with code 45
  (`ROBUST_CHANNEL_PREEMPTIVE_REMOVAL`), then `0x468d264` disables the channel for good.
- A count outside 1 to 200 answers `0x1f`. A client that is not found or a channel that does not stop is only logged: the
  control still answers 0.
- It answers `0x56` on an SR-IOV host whose vGPU plugin runs on the GSP (`bVgpuGspPluginOffloadEnabled`).
- Command, size and table entry are the same in 580.178.04, 615.71.09, 620.73.04 and 620.85.02. The handlers of the other
  releases were not compared.

Stock sends it from CPU-RM with its internal client and device, for programs that imported memory over IMEX
(`src/nvidia/src/kernel/compute/imex_session_api.c`, 620.85.02).

## Replacement hardware execution (RTX 2080, 2026-12-31)

620.85.02 userspace with 620.85.02 and with 580.178.04 firmware, the same result with both. Running: a CUDA kernel that
never ends, an idle CUDA program and an idle Vulkan program.

- `end_programs` returns success after 106 to 125 ms.
- The hung call and later calls of both CUDA programs fail with 719 (`CUDA_ERROR_LAUNCH_FAILED`), also in a new context of
  the same process. The Vulkan program's next `vkQueueSubmit` fails.
- A new CUDA and a new Vulkan program work, also while the ended ones are still open. GSP-RM then unloads cleanly.
- `NV_PCCSR_CHANNEL` of the hung kernel's channel stays at `0x12000000`: disabled, `PENDING_CTX_RELOAD`, busy bit set. So
  the busy bit alone does not tell whether a channel has ended; `Status::ended` in `gpu/channel_idle.rs` does.

Not measured: GA10x, and moving memory after the programs were ended.
