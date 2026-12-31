# Community driver benchmark results

Each row is one capture. Values are medians. An em dash indicates a missing measurement.
Verdict counts apply to the B/A comparison and appear on the candidate row.

| GPU | Architecture | Driver | CUDA init | 3 GiB first touch | Pinned H2D | Pageable D2H | CUDA tg128 | Vulkan tg128 | Better | Worse | Within noise | Result |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| NVIDIA RTX 500 Ada Generation Laptop GPU | ada | nvidia 580.196.07 | 51.6 ms | 26.6 ms | 12 GB/s | 10.1 GB/s | 105 tokens/s | — | — | — | — | [A](ada/nvidia-rtx-500-ada-generation-laptop-gpu-20261215.json) |
| NVIDIA RTX 500 Ada Generation Laptop GPU | ada | nvidia_rs 580.196.07 | 8.21 ms | 26.7 ms | 11.7 GB/s | 9.85 GB/s | 105 tokens/s | — | 6 | 9 | 26 | [B](ada/nvidia-rtx-500-ada-generation-laptop-gpu-20261215.json) |
| NVIDIA GeForce RTX 5070 Ti | blackwell | nvidia 590.48.01 | 44.7 ms | 5.23 ms | 23.8 GB/s | 12.2 GB/s | 395 tokens/s (worker failed) | 461 tokens/s (worker failed) | — | — | — | [single](blackwell/nvidia-geforce-rtx-5070-ti-20261225-a29d3474.json) |
| NVIDIA GeForce RTX 5070 Ti | blackwell | nvidia 580.178.04 | 44.5 ms | 5.25 ms | 23.6 GB/s | 12.4 GB/s | — | — | — | — | — | [A](blackwell/nvidia-geforce-rtx-5070-ti-20261226-0586c2d6.json) |
| NVIDIA GeForce RTX 5070 Ti | blackwell | nvidia_rs 580.178.04 | 3.58 ms | 4.56 ms | 23.2 GB/s | 12.3 GB/s | — | — | 24 | 1 | 12 | [B](blackwell/nvidia-geforce-rtx-5070-ti-20261226-0586c2d6.json) |
| NVIDIA GeForce RTX 5070 Ti | blackwell | nvidia 580.178.04 | 43.6 ms | 5.28 ms | 23.1 GB/s | 12.1 GB/s | — | — | — | — | — | [A](blackwell/nvidia-geforce-rtx-5070-ti-20261226-1be317ff.json) |
| NVIDIA GeForce RTX 5070 Ti | blackwell | nvidia_rs 580.178.04 | 3.53 ms | 4.56 ms | 23.5 GB/s | 12.3 GB/s | — | — | 25 | 1 | 11 | [B](blackwell/nvidia-geforce-rtx-5070-ti-20261226-1be317ff.json) |
| NVIDIA GeForce RTX 5070 Ti | blackwell | nvidia 580.178.04 | — | — | — | — | 396 tokens/s (worker failed) | — | — | — | — | [A](blackwell/nvidia-geforce-rtx-5070-ti-20261226-a5e9541e.json) |
| NVIDIA GeForce RTX 5070 Ti | blackwell | nvidia_rs 580.178.04 | — | — | — | — | 396 tokens/s (worker failed) | — | 0 | 0 | 0 | [B](blackwell/nvidia-geforce-rtx-5070-ti-20261226-a5e9541e.json) |
| NVIDIA GeForce GTX 1060 3GB | pascal | nvidia 580.196.07 | 7.68 ms | 9.45 ms | 3 GB/s | 2.38 GB/s | 89.6 tokens/s | — | — | — | — | [A](pascal/nvidia-geforce-gtx-1060-3gb-20261215.json) |
| NVIDIA GeForce GTX 1060 3GB | pascal | nvidia_rs 580.178.04 | 4.77 ms | — | — | — | — | — | 1 | 0 | 2 | [B](pascal/nvidia-geforce-gtx-1060-3gb-20261215.json) † |
| NVIDIA GeForce GTX 1650 | turing | nvidia 580.196.07 | 35.9 ms | 27.9 ms | 11 GB/s | 7.63 GB/s | 92.7 tokens/s | — | — | — | — | [A](turing/nvidia-geforce-gtx-1650-20261215.json) |
| NVIDIA GeForce GTX 1650 | turing | nvidia_rs 580.196.07 | 10.6 ms | 27.8 ms | 10.4 GB/s | 8.17 GB/s | 92.6 tokens/s | — | 12 | 1 | 27 | [B](turing/nvidia-geforce-gtx-1650-20261215.json) |

† A and B report different NVIDIA driver versions, so they used different userspace libraries, and the comparison does not isolate the kernel driver.

*LLM load times are shown but not ranked. The tool reads the model once before the timed load, but the page cache state during that load is unknown.*
