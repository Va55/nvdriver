# PCIe GV100 power provenance and offline replay

## What the fields measure

| Field | Source and meaning | Timing and availability |
| --- | --- | --- |
| Board input power | The GV100 worker takes the board total from PMU `PWR_DEVICE` COPY_OUT channel 0 on the tested PCIe boards. The worker also has a CPU INA3221 path for boards where that sensor is reachable. The worker exposes the PMU board sample in µW through `power1_input`. Earlier builds used `power1_average` for that single sample. R580's PMGR GET_STATUS (`0x2080a613`) board header at `+0x08` supplies instantaneous mW, and the GMCAPI reader uses RUSD `instPowerUsage.instGpuPower` in mW. | A read reports a sample with the sensor's acquisition time when available. Read time, cache TTL and firmware polling cadence give no averaging window. |
| Windowed board average | The static stock R580 analysis identifies a distinct RUSD `avgPowerUsage.averageGpuPower` field in mW on the `0x2080a637` path. The `0x2080a613` fallback clears the average section's timestamp. The current hwmon RUSD reader uses the instantaneous section. | The average section's timestamp indicates validity and update. The analyzed layout gives no averaging duration. A publishable average requires a proven window for that provider. Missing or unqualified averages are gaps. |
| Configured cap and operator request | GV100 keeps the accepted operator request separate from the configured target. The published `power1_cap` is the configured override when present or the VBIOS/default target. The worker may lower clocks in response to input limits or other constraints. R580's `0x2080e61e` is an arbitration input and RUSD `powerLimitGpu.requestedmW` records the request. | The operator request belongs to the relevant binding/runtime. The configured value and its readback establish policy, with enforcement checked independently. |
| Verified effective limit | An R580 `0x2080a61f` arbitration output at `+0x04` or RUSD `powerLimitGpu.enforcedmW`, tied to the correct TGP policy and runtime. In the archived R580 implementation the boot selector accepts the first plausible output and the passive reply mirror accepts a decoded cap without checking the TGP selector. The archived policy-selection review addresses policy identity and retained discovery. [PR #3917](https://github.com/nvdriver/nvdriver/pull/3917) | A usable measurement needs its own freshness. The current R580 direct `power1_cap` publish follows the adapter's static-limit path, so the synthetic stale-cap checks specify a reference result. The RUSD live-limit publication uses the existing source-age machinery. |
| Throttle state | The observed performance reason describes a clock constraint. Power, reported cap, clock and reason are individually sampled observations. | The archived load observation reports 239,347 mW and reason `0x4` while the configured cap is 240 W. Recovery reports 62,084 mW and reason `0x0` with the same configured cap. Sampled watts alone cannot diagnose throttling or prove an independently verified limit. |

The synthetic vectors separate the 166 W time-weighted average, 211.3 W instantaneous
sample, 225 W request, 190 W arbitration output and throttle reason. They test expiry,
policy identity, missing windows and valid zero. Historical Tesla reads of
`power1_average` ranged from cold `ENODATA` to 41.629 W idle and 88.535 W under load.
Their observation clock differs from the kernel log clock.

## PCIe rail archive

`gv100_power_rails.csv` contains the power and current from diagnostic log
stage 91 or 920 and, where present, voltage and the slot type word from
stage 921. `power_provenance.json` records the PCI addresses and masks.
The sample key is **capture, GPU ID and COPY_OUT sequence**. The guest
PCI function and GPU ID can repeat in a different capture. The two CSV
timestamps are guest kernel log observations for the corresponding tuple
components. Sensor acquisition time was unrecorded by those stages. Zero
values from the three diagnostic-only channels are excluded by the monitor
mask. Capture selection, channel numbers and distinct clocks survive replay.

For each of five captures the CSV retains three complete groups, including the
minimum and maximum channel 0 power. Tesla default sample 12 anchors the mutations.
The table counts all original groups. JSON counts the retained groups.
Check **3 + 6 = 0** and **4 + 5 = 6** independently in mW and mA.
Channel 6 is a subtotal. VBIOS and RM wire channel types use separate encodings.

| Capture | Monitor mask | Complete groups | Serial archive SHA-256 |
| --- | ---: | ---: | --- |
| Quadro default, `run1-default/serial.log` | `0x4ff` | 74 | `a06646af3da55b4c37e3f125435bb2a3a7f22ecb317e64a856b5d18719055960` |
| Quadro PMU enabled, `run2-pmu-power/serial.log` | `0x4ff` | 74 | `8a06f94bb53ff779417975f6559657de5b6668e304f5b95e008b5e8deb6b56f3` |
| Tesla default, `part1a-tesla-default-serial.log` | `0xff` | 32 | `38b2a24d273d58f0fdbbe70b2be14539ce575dcb4b9a0c07887cbc4b9b5c9031` |
| Tesla PMU enabled, `part1b-pmu1-serial.log` | `0xff` | 32 | `fcad18ea4a6d56cb056b72d480bfb6af6301a02ed1964e93a9dc8d7248e3d75e` |
| Quadro cross-reference, `part1c-quadro-xref-serial.log` | `0x4ff` | 8 | `dc0d505037f4bdfb744c03c4d9194049c87823bd791b1d56c71b1586fa3cbf57` |

Quadro and Tesla used separate diagnostic builds. The governor observation
comes from another diagnostic build in `04-ours-240/serial.log` (SHA-256
`b225108a2c338a1b2cdffe52758980a0e4e7b94a2f54d8b3713ee27db54cc2b8`). Probe
elapsed time dates the observation. Individual query and acquisition times
are unrecorded. These observations provide context for idle, load and recovery.

## Wire-format replay

The sparse stock 580.178.04 Tesla PCIe replay (CPU RM, `0000:0c:00.0`) selects
`0x83ff` in GET_INFO and `0x39` in GET_STATUS. The latter reports 37,375 mW
and channels 0, 3, 4 and 5. Rediscovery changes a descriptor while preserving
the old status bytes to check that stale slots are rejected.

| Member of the archived serial capture | Payload SHA-256 |
| --- | --- |
| `ctrl_2080a612_pwr_monitor_get_info.bin` | `adcfd65a2f21c7b7d75d813ad6cfe5cfe5193ea0384354149f3ecdc2f3ed170b` |
| `ctrl_2080a613_pwr_monitor_get_status.bin` | `d56e1b2c6bda4b95a5af17bcdc30843d3cde4314fd7e4a9d64ff22322e305324` |

The stock Tesla serial archive SHA-256 is
`d3e31e0baeb3419f3f44a042b6cbab69037e1570eb6c6d40faa6de07c1e7cbc1`.
The cap reply and average window are synthetic. A historical GSP payload
with verifiable TGP selection and an evidenced average window was unavailable.
The replay leaves GSP scope at static source findings and decoder checks.

```sh
python3 -B tests/offline/test_power_provenance.py -v
cargo test --offline -p nv-rs-core --lib power_provenance
```

## Live PCIe GV100 power qualification

The stock and replacement arms used a Quadro GV100 (`10de:1dba`, host
`0000:04:00.0`) and a Tesla V100 PCIe 16 GiB (`10de:1db4`, host `0000:0e:00.0`)
in separate single-GPU VFIO guests. The archived replacement runs used the same
module on both boards. A separate diagnostic module read
completed PMU COPY_OUT slots and logged the governor's limit argument. It
issued the same PMU commands as the archived replacement. Every run used the factory
power settings and the same FP32 CUDA step. The 29 samples span 4 s idle, 7 s
of CUDA load, and 3 s of recovery. The first sample in each phase can straddle
the edge.

| Board and driver | Median idle W | Median CUDA W | Median recovery W |
| --- | ---: | ---: | ---: |
| Quadro, stock 580.178.04 | 46.915 | 103.738 | 58.583 |
| Quadro, archived replacement | 46.277 | 83.552 | 46.962 |
| Tesla, stock 580.178.04 | 38.380 | 83.491 | 43.918 |
| Tesla, archived replacement | 41.005 | 72.946 | 41.298 |

### Rail identity

BIT P tables 0x3c, 0x28 and 0x2c and stock `_nv013045rm` and `_nv015503rm`
identify three 5 mΩ shunts. Channel 0 sums all three. Channel 6 sums the last
two. Quadro channel 10 shares the latter's rail code `0xfb`.

The reference boards each have a single board-side 8-pin auxiliary socket.
They can use a split cable with two PSU-side plugs. The ROMs and the load step
identify two separate shunt readings. Their board pin and cable wiring remains
unverified. `power2_input` and `power3_input` serve the slot and the external
subtotal. Reads of `power4_input` and `power5_input` returned `ENOENT` in both
archived replacement arms. [Quadro GV100 Quick Start Guide, step 8](https://images.nvidia.com/content/quadro/product-literature/user-guides/176-0164-200-quadro-gv100-qsg-108x140mm-r10-hr.pdf#page=6), [Tesla V100 PCIe Product Brief, Table 1 and Figure 4](https://www.nvidia.com/content/dam/en-zz/Solutions/Data-Center/tesla-product-literature/Tesla-V100-PCIe-Product-Brief.pdf#page=12)

All 58 stock `0x2080a613` replies selected `0x7f` and contained channels
0–6. Both `ch0 = ch3 + ch6` and `ch6 = ch4 + ch5` closed exactly in mW
and mA, as did 72 Quadro and 74 Tesla completed replacement COPY_OUTs.
The new Rust replay uses load sample 15 from each stock guest and checks
that the selected external subtotal is excluded from the shunt map.

### Average and effective limit

Stock `_nv051683rm` sums polled power tuples at `+0x24 + 0x204 * ch` into
the header at `+0x08`. Instantaneous and polled values coincided in all 58
stock samples and 1,022 diagnostic channel observations. The PMGR history
ring and RUSD average field establish no usable averaging window here.

NVML field 185 (`POWER_AVERAGE`) returned `NOT_SUPPORTED` in all six
arms, while field 186 (`POWER_INSTANT`) succeeded. The archived replacement's
`power1_average` returned `ENODATA`. The evidence qualifies the sampled
interfaces and leaves the firmware's internal filtering window unknown.

Both tested ROMs rate TGP row 2 at 250 W. Stock `0x2080a618` associates
row 2 with semantic selector 1. `0x2080a61f` resolves that selector through
`_nv015619rm`, calls the policy output method, and writes mW at `+0x04`.
Stock returned 250,000 mW in every sample, matching NVML's enforced limit
and field 190. The replacement reports the configured target in both
`0x2080a61f` and `power1_cap` (250,000,000 µW after activation).

The diagnostic worker applied the VBIOS-derived input ratios to the same
COPY_OUT used for each tick. The recorded targets exactly matched
`min(configured, slot_limit * ch0 / ch3, external_limit * ch0 / ch6)`
using integer mW at all 144 paired ticks. The Quadro target ranged from
216,301 to 235,229 mW across the run and the Tesla from 220,604 to 250,000 mW.
The stock and replacement NVML clock reasons were zero in the userspace
samples. The workload peaked at 104.470 W on stock and 84.103 W on the
archived replacement, so these runs qualify policy readback and governor
inputs below saturation.

### Replay sources

| Reply excerpt used for replay | VFIO run ID | Serial SHA-256 |
| --- | --- | --- |
| Quadro `0x2080a613`, sample 15 | `69ce63c8788b48c79e0263a32a0e6adf` | `afc8758dc826539029b0565fd5bb5149d4aded6c0f0c672482a2eb5f38c9d6b9` |
| Tesla `0x2080a613`, sample 15 | `13f1828e0ea84bd68ceceadef5ce638b` | `832a91a2a8d0b779b29e2ae60f78ec26fb0eb88ec753d4113f9f0358aed36e4f` |
