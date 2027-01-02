# GTX 1080 Ti (GP102) running Qwen4 with CPU offload

On 2026-12-06 one headless EVGA GTX 1080 Ti ran the same `llama-server` workload
first on [`gp102-1080ti` at `c2054d72`](https://github.com/randomchaos7800-hub/nvdriver/commit/c2054d7273c23094c77e37df29890e99d7f5cdd5)
and then on NVIDIA 580.178.04. These are historical physical-card measurements.
They do not establish CUDA or display support on current `master`.

## Setup

- GP102 (`10de:1b06`), 11 GiB GDDR5X, VBIOS `86.02.39.00.90`.
- Bare metal, i7-9700K, openSUSE Tumbleweed, kernel `7.3.6-2-default`.
  Both runs used 580.178.04 userspace. The nvdriver run used the RM API namespace launcher.
- Qwen4-35B-A3B UD-IQ4_NL, CUDA 12.9 build of llama.cpp, one slot,
  `-ngl 99 -fa on -ctk q8_0 -ctv q8_0 -t 7`. The model exceeded VRAM.
  `--n-cpu-moe` kept the first 24 or 28 layers' experts in system RAM.

## Results

Configurations A and B ran without speculative decoding. Each server processed
three short requests before three repetitions of the same 4,401-token prompt
with 64 generated tokens each. The client set `cache_prompt=false`,
`temperature=0` and `seed=1`. The table gives separate medians for the three long
requests in tokens/s.

| Context / CPU expert layers | nvdriver prefill | Stock prefill [O] | nvdriver decode | Stock decode [O] |
|---|---:|---:|---:|---:|
| 32,768 / 24 | 515.7 | 517.0 | 36.43 | 35.73 |
| 131,072 / 28 | 464.0 | 466.1 | 34.42 | 33.69 |

The context settings are capacities. Both rows used the same prompt length.
The second long request in `rs_A` produced this log entry.

```text
long run2: prompt_n=4401 pp=515.7 t/s  gen_n=64 tg=36.43 t/s draft_n=None acc=None
```

The three A decode rates were 35.68, 36.43 and 36.87 on nvdriver
and 35.56, 35.73 and 35.75 on stock.

The nvdriver logs report a peak memory clock of 5508 MHz. Stock sampled at
5005 MHz in P2. The runs used different clocks and a fixed driver order, and the
archive does not identify the exact llama.cpp revision or model digest.
The small differences do not isolate driver overhead. The table excludes the
separate stock clock-offset experiment, which hit Xid 62.

## Evidence

- [Hardware and driver setup, including the offset failure](https://github.com/randomchaos7800-hub/inference-research/blob/7a55b3355030eb9d695e3b56d5e2d0044a9b23be/gtx1080ti-nvdriver/README.md#setup)
- [Server settings](https://github.com/randomchaos7800-hub/inference-research/blob/7a55b3355030eb9d695e3b56d5e2d0044a9b23be/gtx1080ti-nvdriver/qwen4/memclk-20261206/run.sh) and [request generator](https://github.com/randomchaos7800-hub/inference-research/blob/7a55b3355030eb9d695e3b56d5e2d0044a9b23be/gtx1080ti-nvdriver/qwen4/scripts/cli.py)
- [Raw timings and clock summaries](https://github.com/randomchaos7800-hub/inference-research/blob/7a55b3355030eb9d695e3b56d5e2d0044a9b23be/gtx1080ti-nvdriver/qwen4/memclk-20261206/memclk-1206/run.log) under `rs_A`, `stock_A`, `rs_B` and `stock_B`.

I checked the medians against the archived log and scanned this report for host
and user names, local paths, GPU UUIDs, serial numbers and network addresses.
None are included. No new hardware run was performed.
