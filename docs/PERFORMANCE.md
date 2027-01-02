# Performance vs. proprietary NVIDIA drivers

Measured results and the benchmark tools behind them. Moved from the README; see [PARITY_AND_UNLOCKS.md](PARITY_AND_UNLOCKS.md) for the verification status of each device.

## Tesla V100 (`GV100`, SXM2 32GB & 16GB) — Head-to-Head vs. Proprietary `580.178.04`

Measured on identical physical Tesla V100-SXM2 hardware inside disposable VFIO VMs (`0000:b2/b3:00.0` 32GB, plus 4× SXM2-16GB NV2 mesh for 4-GPU NVLink and Auto P8 V/F; full breakdown in [docs/v100-notes.md](v100-notes.md) and [docs/PARITY_AND_UNLOCKS.md](PARITY_AND_UNLOCKS.md)):

| Benchmark | Proprietary `580.178.04` (`877.5 MHz` HBM2) | `nvdriver` Default (`877.5 MHz` HBM2, auto P8) | **`nvdriver` Opt-in Tuned** (`1107 MHz` HBM2 `v100_hbm_ndiv=82` + `1425–1530 MHz` V/F) | Tuned / Default vs. Proprietary |
|---|---:|---:|---:|---:|
| **PyTorch STREAM Triad** (768 MiB) | `821.85 GB/s` | `831.78 GB/s` | **`1,040.75 GB/s`** | **+26.6% (>1 TB/s!)** |
| **HBM2 D2D Copy** (512 MiB) | `819.01 GB/s` | `817.51 GB/s` | **`1,018.28 GB/s`** | **+24.3% (>1 TB/s!)** |
| **FP16 Tensor Core GEMM** (`8192³`) | `97.69 TFLOPS` | `103.39 TFLOPS` | **`107.17`** *(`1425 MHz`)* / **`110.83 TFLOPS`** *(`1530 MHz` V/F)* | **+9.7% to +13.5%** |
| **FP32 GEMM** (`8192³`) | `14.18 TFLOPS` | `13.91 TFLOPS` | **`14.37 TFLOPS`** | **+1.3%** |
| **Memory-Bound LayerNorm + GELU** | `2.612 ms` | `2.636 ms` | **`2.126 ms`** | **1.23× faster (-18.6%)** |
| **`llama.cpp` Prompt Eval (`pp512`)** | `31,067 tok/s` | `32,886 tok/s` | **`34,884–35,162 tok/s`** | **+12.3% to +13.2%** |
| **`llama.cpp` Token Gen (`tg128`, 135M)** | `516.84 tok/s` | `461.38 tok/s` | **`498.70 tok/s`** | **96.5% parity** |
| **Transformer Layer Fwd + Bwd** | `13.245 ms` | `14.174 ms` | **`12.789–12.885 ms`** | **1.03×–1.04× faster (-2.7% to -3.4%)** |
| **CUDA Graph 50-op Replay** | `76.17 µs` | `80.20 µs` | **`80.20 µs`** | **95.0% parity** |
| **PCIe Pinned H2D / D2H** (256 MiB) | `12.39 / 13.16 GB/s` | `12.37 / 13.16 GB/s` | **`12.40 / 13.16 GB/s`** | **100% parity** |
| **2-GPU / 4-GPU NVLink 2.0 `NV2` (Bidir / Unidir)** | `94.0 / 48.1 GB/s` | **`96.43–96.98 / 48.22–48.49 GB/s`** *(24/24 links)* | **`96.43–96.98 / 48.22–48.49 GB/s`** | **100.2%–103.2% parity** *(25.781 Gbps)* |
| **Idle Power (1-GPU SXM2, Auto P8)** | `42.0 W` *(P8 `644 mV`)* | **`25.83 W`** *(P8 `300 MHz / 650 mV`)* | **`25.83 W`** | **-16.2 W (-38.5%)** |
| **Live Power-Cap Governor (`nvidia-smi -pl`)** | `300 W → 185 W → 300 W` | **5 Hz live PMU V/F stepping** *(`<= 2 s`)* | **5 Hz live PMU V/F stepping** *(`<= 2 s`)* | **Full live V/F parity** |

*Defaults on `master` keep `v100_hbm_ndiv=0` (`877.5 MHz`) and cap automatic open-loop GPC boost at `1290 MHz` (`v100_p0_gpc_ndiv=511`, `#1676`) for all-bin stability; opt into higher clocks manually (`v100_hbm_ndiv=82`, `v100_p0_gpc_ndiv=190/204`) or let [`nvdriver-tune`](AUTO_TUNE.md) calibrate each card automatically with a live `/dev/kmsg` fault ratchet.*

### Investigating the V100 tg128 gap

The default rates above imply about 233 µs extra per generated token. To check
the [Round 3 graph submission finding](../reports/perf-optimization-log.md),
use `python3 tools/perf_bench.py --graph-breakdown` on both drivers under matched conditions.
For `cuda_graph_1op` and `cuda_graph_50ops`, `_submit_us` measures host time
through the last replay call (including any backpressure), `_us` includes the
final synchronization, and `_event_us` times a separate batch on the CUDA stream.
Each value is a mean over 200 replays. Stream time can include idle gaps.
After each timed batch, the benchmark checks all 1,024 FP32 elements against
the expected sum of eager additions and graph replays, including warmups.
Readback is outside the timing interval. A mismatch fails the benchmark.
Compare the one-op times first, then `(50-op − 1-op) / 49` for incremental cost.
These PyTorch graphs do not measure how many replays llama.cpp uses per token.

### Interpreting GV100 utilization and throughput reports

The [PG503-216 report (#2259)](https://github.com/nvdriver/nvdriver/issues/2259) measured about 80% GPU
utilization on nvdriver v0.4.0 versus 99.5% on stock. [#2367](https://github.com/nvdriver/nvdriver/pull/2367)
merged a correction: the GPU activity counter now includes copy-engine work as well as graphics/compute
work. The corrected counter was not retested on that board in the issue, so it is unknown how much of the
reported difference it explains. The decode runs also accepted different fractions of draft tokens.

An [equal-clock follow-up](https://github.com/nvdriver/nvdriver/issues/2259#issuecomment-8091595880)
compared stock `580.178.04` with a Dec 26 development build (`master` plus open GV100 changes) on a
V100 PCIe 16 GB and a Quadro GV100. With llama.cpp, Llama 2 7B Q4_0 and no draft model, median 4,096-token
prefill and generation rates were within 1.4% on both cards at 1,290 MHz. This does not resolve the
original decode gap with a roughly 1M-token prompt on the PG503-216. A comparable retest would use the same card, prompt,
core and memory clocks, and repeated runs with draft decoding disabled on both drivers.

## Bare-Metal Multi-GPU Tesla V100 Scaling & Production Runs (8× SXM2-32GB & 4× SXM2-16GB)

| Workload | Measured on `nvidia_rs.ko` |
|---|---|
| **8× V100 HBM2 STREAM Triad (`1107 MHz`)** | **`8,334.1 GB/s` (`8.33 TB/s`)** aggregate (`1,041.3–1,041.9 GB/s` per GPU) |
| **8-GPU PyTorch/NCCL `AllReduce` (FP16 256 MiB)** | **`59.71 GB/s` BusBW** (`34.12 GB/s` AlgBW, `max_err = 0.0`) |
| **8-GPU PyTorch DDP Transformer (92.4M, FP16 AMP)** | **`497,072 tok/s`** (`970.8 samples/s`, **`275.4 TFLOPS`** eff., `0.0e+00` weight parity) |
| **8-GPU Simultaneous FP16 / FP32 GEMM (`8192³`)** | **`776.14 TFLOPS` FP16 / `103.44 TFLOPS` FP32** aggregate (`1290 MHz`, `97.00–97.03 TFLOPS`/GPU; `106.8–110.8 TFLOPS`/GPU @ `1425–1530 MHz`) |
| **8-GPU Layer-Split `llama.cpp` (`-sm layer`, 256 GiB)** | **`30,169.8 tok/s` `pp512`**, **`492.28 tok/s` `tg128`** across all 8 GPUs |
| **4× V100-SXM2-16GB Multi-Replica LLM (`12× llama-server`)** | **3 concurrent replicas/GPU** (`15,246 MiB`/GPU, `92–94%` util, `190–243 W`), hidden-BAR2 fault method buffers, 0 faults, clean P8 idle return |
| **4× V100-SXM2-16GB Audio/AI (`faster_whisper` + Applio RVC)** | **`97–98%` sustained util** at `300 W` live TDP governor (`1200–1425 MHz` stepping), 0 faults |

## GeForce RTX 4060 (`AD107`, Ada Lovelace) — Head-to-Head vs. Proprietary `580.196.07` & Stage 2 Desktop

Measured on the same physical RTX 4060 (`10de:2882`, `8 GiB` GDDR6, 115 W limit) inside identical disposable VFIO VMs ([docs/40-series-notes.md](40-series-notes.md), [docs/PARITY_AND_UNLOCKS.md](PARITY_AND_UNLOCKS.md), [Stage 2 desktop/video/audio report](FIELD-REPORT-rtx-4060-ad107-desktop-video.md)):

| Benchmark / Capability | Proprietary `580.196.07` | `nvidia_rs.ko` Default / Built-in Tuning | Delta vs. Proprietary |
|---|---:|---:|---:|
| **Cold CUDA Init** *(no `nvidia-persistenced`, median of 3)* | `1,632.8 ms` | **`167.0 ms`** *(2nd+ run; `1,711.6 ms` 1st boot)* | **9.8× faster (-89.8%)** |
| **CUDA Parity Suite** *(77/77 checks, 0 diffs)* | `5,526.2 ms` *(cold)* / `2,126.7 ms` *(warm)* | **`2,253.5 ms`** | **2.45×** *(cold)* / **94.4%** *(warm)* |
| **1080p NVENC** *(300f, `h264`/`hevc`/`av1`, bit-identical)* | `98.2–99.6` *(cold)* / `231.2–233.1 fps` *(warm)* | **`218.6–220.5 fps`** | **2.21–2.23×** *(cold)* / **94.1–95.4%** *(warm)* |
| **1080p NVDEC** *(300f, `h264`/`hevc`/`av1`, bit-identical)* | `107.2–118.3` *(cold)* / `285.4–367.9 fps` *(warm)* | **`266.7–339.0 fps`** | **2.49–2.87×** *(cold)* / **90.3–95.9%** *(warm)* |
| **Concurrent 720p `h264_nvenc` Streams** (`unlock_nvenc_sessions=1`) | `8 / 12` *(capped, err 21)* | **`12 / 12`** *(×2 batches, 0 err)* | **Cap removed (default)** |
| **VRAM STREAM Triad / D2D Copy** *(warm)* | `253.76 / 251.20 GB/s` | **`253.61 / 251.25`** *(def)* · **`261.43 / 258.98`** *(`disable_cuda_p2=1`)* · **`292.75 / 289.94 GB/s`** *(`+200/+2000`)* | **99.9–100%** *(def)* / **+3.0% to +15.4%** *(tuned)* |
| **cuBLAS `4096³` FP32 SGEMM** *(warm)* | `8.10 TFLOPS` | **`8.48–8.62 TFLOPS`** *(P0 / `+180/+1500`)* | **+4.7% to +6.4%** |
| **FP16→FP32 Tensor Core** *(with optional pre-boot [`Zagitta/gpu-unlock`](https://github.com/zagitta/gpu-unlock))* | `34.37` *(PTX)* / `32.82 TFLOPS` *(cuBLAS)* | **`60.73`** *(PTX)* / **`54.55–59.43 TFLOPS`** *(cuBLAS)* | **+76.7% / +66.2%–81.1%** |
| **CPU Launch Submit / 50-op Graph Replay** *(locked clocks)* | `1.93 µs` / `38.37 µs` | **`1.66 µs`** / **`34.61 µs`** | **-14.0% / -9.8% latency** |
| **Standalone Stage 2 Desktop, 3D & HDMI Audio** (`3440×1440@50Hz`, `#1659`–`#1667`) | — | **`kmscube` `49.98 fps`**, **`glmark2-wayland` `6,182`**, **`vkmark` `11,392`**, `CursorImm` **`5.6 µs/move`**, async tearing flip **`102.1 fps`** *(2× refresh)*, 4K60 NVDEC **`154 fps`**, 4K60→AV1 **`87 fps`**, HDMI audio ELD + 48 kHz ALSA PCM | **0 Xid 56, clean unload** |

## Cross-Architecture Verified Performance Highlights

| GPU & Architecture | Measured Capability / Benchmark vs. Proprietary | Provenance |
|---|---|---|
| **Tesla P100** (`GP100`, 2× PCIe 16GB) | `p100_hbm_ndiv=62` (`837 MHz` HBM2): **+22% copy bandwidth** and **+7% 27B `llama.cpp` tok/s** vs. stock `580.178.04` (0/130 token diffs) | [#1](https://github.com/nvdriver/nvdriver/issues/1), [#141](https://github.com/nvdriver/nvdriver/issues/141) |
| **GTX 1080 Ti** (`GP102`, 11 GiB, development branch `c2054d72`) | Qwen4-35B-A3B with CPU offload, 32K context, median of three: **515.7 tok/s prefill, 36.43 tok/s decode** (stock `580.178.04`: 517.0 and 35.73). Memory clocks differed. | [field report](FIELD-REPORT-gtx-1080-ti-gp102-qwen4.md) |
| **GTX 1650** (`TU117`, 4GB, VFIO `master`) | `25/25` CUDA parity digests equal to stock `580.178.04`/`580.196.07`, H.264/HEVC NVENC/NVDEC functional passes, `3 GiB` CE-scrubbed `cuMemAlloc` in **`26 ms`** *(stock `26–28 ms`)*, 10/10 reloads | [field report](FIELD-REPORT-gtx1650-tu117-vfio.md) |
| **RTX A4500** (`GA102GL`, 20GB, bare metal) | `llama.cpp` vs. stock `620.73.04`: Qwen3.8-27B **`1,064.87 / 32.73 tok/s`** (`+2.5% / +1.3%`), gemma-4-26B **`3,497.15 / 105.09 tok/s`** (`+1.2% / +0.8%`) | [field report](FIELD-REPORT-rtx-a4500-ga102gl.md) |
| **RTX 3080 Ti** (`GA102`, bare metal) | Dual-4K@60Hz GNOME Wayland desktop (`DP-2` + `HDMI-1`), OpenGL `Xonotic` **`250 fps`**, Vulkan + sparse `Counter-Strike 2` *(Stage 1 modeset bridge)* | [#383](https://github.com/nvdriver/nvdriver/pull/383) |
| **RTX 4070 Laptop** (`AD106M`, 8GB) | Cold CUDA `~0.28 s` vs. `~2.15 s` (**~7.7×**), 12/12 concurrent NVENC vs. 8/12 stock, `+12.8%` STREAM Triad at `+200/+2000` | [field report](FIELD-REPORT-rtx-4070-mobile-ad106.md) |
| **RTX 500 Ada Laptop** (`AD107GLM`, 4GB, VFIO `master`) | `26/26` CUDA parity digests equal to stock `580.196.07`, 12/12 concurrent NVENC, H.264/HEVC/AV1 `ffmpeg`, Vulkan 3D matching stock, 10/10 clean reloads | [field report](FIELD-REPORT-rtx-500-ada-laptop-ad107-vfio.md) |
| **RTX PRO 6000 Blackwell Server** (`GB202`, 2× VFIO, `#1104`/`#1118`) | BF16 **`426 TFLOPS`** *(stock `424–426`)*, FP8 **`~830 TFLOPS`/card** bit-exact, 2-GPU P2P **`43.5–43.6 GB/s`** (`can_device_access_peer=true` vs. `false` on stock), Qwen3-0.6B `56.9` vs. `54.7 tok/s` *(batch 1)* | [#1104](https://github.com/nvdriver/nvdriver/pull/1104), [#1118](https://github.com/nvdriver/nvdriver/pull/1118) |
| **RTX 5060 Ti** (`GB206`, bare metal `master` & 2× VFIO) | Bare-metal `master`: PyTorch 2.11 bit-exact + `llama.cpp` at stock speed on 34 GB MoE ([#1541](https://github.com/nvdriver/nvdriver/issues/1541)); 2× VFIO contributor build (16 GiB BAR1): **+10.4–12.2%** tensor-split prefill vs. stock `615.71.09` | [50-series notes](50-series-notes.md), [#499](https://github.com/nvdriver/nvdriver/issues/499) |

See [docs/PARITY_AND_UNLOCKS.md](PARITY_AND_UNLOCKS.md) for the full 43-chip architecture matrix, verified workload digests, and unlocked-restriction disassembly notes.

## GGUF model loading

`tools/llama_cpp_load.py` checks local GGUF metadata and shard numbering before launching
the runtime. Supply free VRAM in MiB in visible device order. When weights exceed
the total budget, the runtime fitter can choose the GPU split and expert placement.
An explicit `--cpu-experts all` or `--cpu-experts N` uses manual placement and
keeps all experts or the first N layers of experts in host memory. Manual GPU
splits use the remaining budget on each device. File size estimates weight
placement. The runtime also needs space for the KV cache and working buffers.

```sh
python3 tools/llama_cpp_load.py target/models/model.gguf --gpu-mib 30000,30000
```

`--run` times startup and reports CUDA model buffers. Warmup is disabled, and omitting
`--prompt-file` supplies a placeholder prompt and generates zero tokens.
Use `--binary` with a local `llama-completion` built for the model and GPU. Compare
`--load-mode mmap` and `--load-mode dio` with a runtime that supports those options.
Interpret startup timings in light of the operating system's page cache. Use the
repository hardware gate and approved guest workflow before running on the V100s.
[llama.cpp completion options](https://github.com/ggml-org/llama.cpp/blob/master/tools/completion/README.md)

Add `--prompt-file` to measure prompt processing and decoding separately. The JSON
report includes the runtime's processed token count and tokens per second for both
phases. Tune `--threads` and `--threads-batch` independently when using CPU experts.
`--batch-size`, `--ubatch-size`, and `--flash-attn` let you compare GPU settings.
`--prompt-cache-dir` stores prompt state for repeat runs with the same model,
runtime settings, and prompt. Use a directory you own with no other writers.
Compare processed token counts when measuring a cache hit.

```sh
python3 tools/llama_cpp_load.py target/models/model.gguf --gpu-mib 30000,30000 \
  --run --prompt-file prompt.txt --tokens 128 --prompt-cache-dir target/prompt-cache
```

Step 5 Preview requires a compatible runtime for its specific checkpoint. The
experimental GGUF release documents a CUDA fork and the tested architectures.
V100 loading and speed remain unverified here. [StepFun deployment guide](https://github.com/stepfun-ai/Step-5-Preview) · [Experimental GGUF runtime](https://huggingface.co/smalinin/Step-5-Preview-GGUF)

## PyTorch training throughput

`tools/pytorch_training_perf.py` compares gradient synchronization on every
microbatch with synchronization at the end of each optimizer update. Both runs
use the same effective batch. A four-microbatch update needs one synchronizing
backward pass in the deferred mode. The benchmark reports tokens per second,
wall time per update, and CUDA peak allocated memory when applicable. DDP uses
gradient views into reduction buckets. Peak CUDA memory is measured after
warmup and before report generation.

```sh
torchrun --standalone --nproc-per-node=2 tools/pytorch_training_perf.py --device cpu --accumulate 4
```

For an approved CUDA run, select `--device cuda` and use one process per GPU.
`--fp16` enables CUDA autocast with gradient scaling, and `--fused-adamw` lets
you measure the fused optimizer separately. The benchmark uses synthetic,
device-resident batches. `train_update` accepts a sum-reduced loss. When
training with masked labels across DDP ranks, pass the global valid-label count
divided by world size as `loss_normalizer` on each rank. [PyTorch DDP guidance](https://docs.pytorch.org/docs/stable/generated/torch.nn.parallel.DistributedDataParallel.html) · [PyTorch AMP examples](https://docs.pytorch.org/docs/stable/notes/amp_examples.html)

## CUDA transfer and training diagnostics

`python3 tools/perf_bench.py --queued-transfers` also measures pinned H2D and D2H
copies queued on a private CUDA stream. Each timed batch waits for completion
once. The benchmark checks the first and last words of each transfer outside
the timed region. It releases the 512 MiB device-to-device destination buffer
before allocating the 256 MiB pinned host buffer. [CUDA copy synchronization](https://docs.nvidia.com/cuda/cuda-driver-api/api-sync-behavior.html)

The native CUDA DDP harness stores loss samples on-device and reads the full
history once per GPU. The worker barriers still order forward and backward work
before the peer reductions. Use the repository's existing hardware gates for
live diagnostics.
