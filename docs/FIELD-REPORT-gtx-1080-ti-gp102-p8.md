# GTX 1080 Ti (GP102) memory clock at idle

On 2026-12-17, two GTX 1080 Ti cards reported 1251 MHz on the base of
[#1820](https://github.com/nvdriver/nvdriver/pull/1820) and 405 MHz on its
head. Both cards reported P8 on both builds. The change was in the reported
clock. The test did not exercise a P-state transition.

## Physical setup and observations

The [bare-metal system](https://github.com/randomchaos7800-hub/inference-research/blob/7a55b3355030eb9d695e3b56d5e2d0044a9b23be/gtx1080ti-nvdriver/README.md#setup)
ran openSUSE Tumbleweed, kernel `7.3.6-2-default`, with NVIDIA 580.178.04
userspace. Both cards were GP102 (`10de:1b06`, 11 GiB GDDR5X each, VBIOS
`86.02.39.00.90`). The stock kernel driver was never loaded in this session.

The [original test](https://github.com/nvdriver/nvdriver/pull/1820#issuecomment-7807516190)
alternated base, head, base, head with the same module parameters
(`runtime_engines=1 pci_target=* driver_version=580.178.04`). Before the first
open, hwmon returned no data. After the CUDA smoke test and a successful
`nvidia-smi` query, each cycle recorded 12 idle samples of `mem_clock_mhz`
per card. All 12 agreed with the query on each card in each cycle.

| nvdriver commit | Card 0, hwmon | Card 1, hwmon | nvidia-smi, both cards |
|---|---:|---:|---|
| Base `297b1eeaac9d` | 1251 MHz | 1251 MHz | P8, 1251 MHz |
| Head `e6ef394bdc91` | 405 MHz | 405 MHz | P8, 405 MHz |

## Offline check and limits

The [offline PLL decode](https://github.com/randomchaos7800-hub/inference-research/blob/7a55b3355030eb9d695e3b56d5e2d0044a9b23be/gtx1080ti-nvdriver/pr1820-gp102-mclk-20261217/logs/bench/decode-output.txt)
gave 405,000 kHz on the reference path for both cards. The register reads
were taken between loads with no driver bound. They cannot establish the
clock during a load.

CUDA failed on both builds, leaving P0 and the cascaded PLL path untested.
Every unload of either build logged `runtime worker teardown failed (-5)`
and `GPU session quarantined` on both cards. Restoring the previous driver
required a reboot.

I checked the four sets of `-idle#` rows and the eight P8 readings against
the [archived results](https://github.com/randomchaos7800-hub/inference-research/blob/7a55b3355030eb9d695e3b56d5e2d0044a9b23be/gtx1080ti-nvdriver/pr1820-gp102-mclk-20261217/README.md).
A scan of this report found no host or user names, local paths, GPU UUIDs,
serial numbers or network addresses. No new hardware test was run.
