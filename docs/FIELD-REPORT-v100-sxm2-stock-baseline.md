# Field report: Tesla V100-SXM2-32GB (GV100) on the stock driver: clocks, commanded rail and compute preemption

Status: **observed on physical silicon, 2026-12-23.** This is a baseline of the original driver, for comparison with nvdriver. No nvdriver module was loaded.

- **Clocks:** stock raises the commanded rail and all four core clock domains together. At GPC 1290 MHz the fabric clocks are 1170 to 1237 MHz with 750 mV. They reach 1372 to 1447 MHz only with 856 to 862 mV.
- **Preemption:** stock stops a compute kernel in the middle, runs another process and continues the kernel. 59 of 59 test kernels showed it.
- **Limits:** one card, one VBIOS, one session. The rail is the commanded value, not a sensor reading.

Tags: `[O]` observed on the card, `[D]` read from source, `[I]` inferred. The values in the tables and figures are `[O]`, unless the text says otherwise. Measurements and analysis: h4rm0n1c.

## Configuration

| | |
|---|---|
| Card | Tesla V100-SXM2-32GB, `10de:1db5`, VBIOS 88.00.80.00.01, 80 SMs, PCIe 3.0 x16 |
| Host | Linux 6.12.113+deb13-amd64 in a virtual machine, with the GPU passed through |
| Driver | 575.57.08, user level only. No reset, reload or setting change |
| Settings | power limit 300 W (default), ECC on, compute mode Default, no MPS, persistence mode off |
| Other users of the card | an X server, desktop clients and one idle CUDA process (screen streaming). 417 MiB used and 0 % load before the session |
| Duration | 103 s |
| Maximum | 68 °C, 206 W |
| Errors | no Xid, no new kernel message, ECC counters 0 before and after |

## 1. Clocks and rail

### Method

A recorder read the values each 100 ms for 72 s (720 samples), and `nvidia-smi` read temperature, power, clocks and load at the same rate. The sequence was: 10 s idle, 24 s of load, 14 s idle, 8 s of load, idle to the end. The load is a chain of fused multiply-adds with a store and a load every 64 rounds, in 640 blocks of 256 threads, with launches of about 100 ms. It was busy for 99.9 % of each load.

| Value | Control (stock 575.57.08) | Words |
|---|---|---|
| Clock of one domain | `0x20809004`, 1544 bytes. Word `+0x04` = 1, word `+0x0c` = domain bit | entry at `+0x08`: `+0x08` set clock, `+0x14` counted clock, both in kHz |
| Rail | `0x2080b202`, 3232 bytes. Word `+0x00` = `0xff`, word `+0x04` = rail mask from `0x2080b201` | `+0x24` in µV |

Domain bits: GPC `0x1`, XBAR `0x2`, SYS `0x4`, NVD `0x100000`. The meaning of the words is `[I]`, from the values and from the match with `nvidia-smi` for GPC and NVD (its video clock). All replies had status 0.

- **Set clock:** the frequency that the driver reports for the domain.
- **Counted clock:** a second value in the same entry. It follows 1 to 2 s after a change and agrees within 0.6 % in steady state.
- **Rail:** each value is a multiple of 6.25 mV and changes with the clocks, so we treat it as the commanded voltage. Droop is not measured.

### Result

![Set clocks of the four domains and the commanded rail over time, with two load periods](assets/v100-stock-clocks-rail-time.png)

All changes in the 72 s, with set clocks in MHz:

| Time | GPC | XBAR | SYS | NVD | Rail, mV |
|---|---|---|---|---|---|
| idle, 47 °C, 42 W | 1290 | 1237 | 1207 | 1170 | 750 |
| load 1 start + 0.2 s | 1425 | 1350 | 1320 | 1282 | 800 |
| + 0.4 s | 1530 | 1447 | 1417 | 1372 | 856.25 |
| about + 11.5 s, to the end of load 1 (68 °C) | 1530 | 1447 | 1417 | 1372 | 862.5 |
| load 1 end + 2.8 s, 57 to 63 °C, 45 W | 1290 | 1222 | 1192 | 1155 | 743.75 |
| load 2 start + 0.1 s | 1425 | 1357 | 1327 | 1282 | 806.25 |
| + 0.3 s | 1530 | 1447 | 1417 | 1372 | 856.25 |
| + 1.7 s, to the end of the record (14 s after load 2) | 1530 | 1447 | 1417 | 1372 | 862.5 |

The times have a resolution of 0.1 s. The last sample of the record shows 856.25 mV again. The memory clock was 877 MHz all the time.

Counted clocks in steady state, median and range:

| State | Samples | GPC | XBAR | SYS | NVD |
|---|---|---|---|---|---|
| idle before load 1 | 101 | 1293.0 (1292.2 to 1293.7) | 1237.2 | 1207.6 | 1173.3 (1173.0 to 1173.5) |
| load 1, from 5 s to the end | 190 | 1537.2 (1532.2 to 1537.5) | 1447.5 (1447.2 to 1447.6) | 1417.4 (1417.1 to 1417.6) | 1372.4 (1372.0 to 1372.6) |
| idle before load 2 | 39 | 1289.7 (1289.5 to 1289.8) | 1222.3 (1222.2 to 1222.5) | 1192.5 | 1161.0 (1160.5 to 1161.1) |

### Comparison with the fabric clocks of nvdriver

![Fabric clock against commanded rail, with the default values of nvdriver](assets/v100-stock-fabric-vs-rail.png)

nvdriver's default fabric clocks are XBAR 1380, SYS 1410 and NVD 1350 MHz `[D]` (`src/nvidia/src/gpu/gv100_p0_boost.rs`). This session did not measure nvdriver.

`[I]` With straight lines between the measured points, this card would use these rails for them:

| Domain | Points used (MHz at mV) | nvdriver default | Interpolated rail |
|---|---|---|---|
| XBAR | 1357 at 806.25, 1447 at 856.25 | 1380 | 819 mV |
| NVD | 1282 at 806.25, 1372 at 856.25 | 1350 | 844 mV |
| SYS | 1327 at 806.25, 1417 at 856.25 | 1410 | 852 mV |

`[I]` At GPC 1290 the fabric clocks fell by 15 MHz when the rail fell by one step. So the driver probably selects them from the rail and not from the GPC clock alone. The values at 1530 MHz can be a limit and not the highest clock possible at that rail.

**Not shown.** This does not prove why some V100 cards fail with nvdriver (#1838, #1995, #2124). It does not show that a lower voltage fails: the stock values include margin.

## 2. Compute preemption

### Method

- **Long kernel:** 640 blocks of 256 threads, that is 8 blocks on each of 80 SMs and 2048 threads on each SM. This fills all warp slots. It ends only by time. Thread 0 of each block reads the global timer of the GPU in a loop, and records each interval longer than 50 µs as a pause. It also records start, end and SM.
- **Small kernel:** one thread that writes the global timer. A second process starts it, waits for its end, and sleeps for 50 ms. The latency is the host time from launch to the end of the synchronisation.
- **Rule:** the result is "shown" only if the 640 blocks are on 80 SMs with 8 on each, are all resident together for more than 2.5 s, and at least 95 % of 20 or more small kernels have a GPU time inside a pause of **every** block.

### Result

![Pauses of the long kernel on all 80 SMs at the times when the small kernel ran](assets/v100-stock-preemption.png)

| Test | Small kernels | Median | 95 % | Maximum |
|---|---|---|---|---|
| alone, before | 60 | 0.058 ms | 0.204 ms | 0.219 ms |
| other process, long kernel of 3 s resident | 59 | 0.620 ms | 0.937 ms | 2.597 ms |
| same process as before, but outside the long kernel | 80 | 0.038 ms | 0.197 ms | 0.250 ms |
| alone, after | 40 | 0.073 ms | 0.248 ms | 0.276 ms |

- **Long kernel:** all 640 blocks started within 2 µs and were resident together for 3000.0 ms.
- **Pauses:** each of the 59 small kernels ran inside a pause of all 640 blocks. Those pauses were 479 to 551 µs long.
- **Control, all slots full, same process:** the small kernel waited 1300 ms, to the end of the long kernel.
- **Control, one block, same process:** the small kernel took 0.058 ms and the long kernel continued. So the test can see parallel execution when slots are free.
- **Kill:** after SIGKILL 1.5 s into a 5 s kernel, the process was gone in 20 ms. The small kernels of the other process continued, with no Xid.

**Pauses without a small kernel.** The long kernel also had 3 or 4 pauses in 2 s with no test process beside it. In the 3 s run, one block had 64 pauses, and 5 of them had no small kernel inside. `[I]` The other programs on the card are the probable cause. These pauses do not count for the result.

**Why this is not something else.** No slot was free, so the small kernel could not run beside the long one. No block started or ended near the small kernels, so the switch was not at a block boundary. MPS was off. With altered data (one block without a pause, or one SM without blocks) the evaluation gives "inconclusive".

**Not shown.** That all saved state is correct after a switch. That nvdriver does the same.

<details><summary>All 59 small kernels during the long kernel (CSV)</summary>

`gpu_time_ms` is the GPU time after the start of the first block. The pause columns are the range over the 640 blocks.

```csv
probe,gpu_time_ms,latency_ms,blocks_paused,shortest_pause_us,longest_pause_us
1,42.2,0.747,640,525,551
2,92.9,0.631,640,510,537
3,143.6,0.619,640,502,526
4,194.6,0.942,640,490,512
5,245.3,0.623,640,506,529
6,296.0,0.616,640,509,530
7,346.7,0.627,640,508,528
8,397.4,0.622,640,504,528
9,448.1,2.597,640,515,536
10,500.9,0.733,640,499,519
11,551.6,0.594,640,497,518
12,602.2,0.606,640,495,517
13,652.9,0.627,640,500,523
14,703.6,0.595,640,498,516
15,754.3,0.632,640,499,523
16,805.3,0.951,640,499,523
17,856.0,0.602,640,494,516
18,906.7,0.657,640,499,520
19,957.4,0.615,640,515,537
20,1008.1,0.622,640,500,522
21,1058.8,0.623,640,501,519
22,1109.4,0.614,640,496,521
23,1160.1,0.620,640,511,534
24,1210.8,0.608,640,500,521
25,1261.5,0.623,640,508,524
26,1312.2,0.622,640,508,531
27,1362.9,0.644,640,510,532
28,1413.9,0.897,640,479,503
29,1464.6,0.615,640,499,522
30,1515.3,0.620,640,498,520
31,1566.0,0.613,640,498,521
32,1616.7,0.622,640,510,530
33,1667.3,0.616,640,505,526
34,1718.0,0.648,640,500,521
35,1768.7,0.606,640,496,519
36,1819.4,0.611,640,500,525
37,1870.1,0.694,640,486,510
38,1920.8,0.536,640,490,511
39,1971.5,0.611,640,499,524
40,2022.5,0.937,640,490,508
41,2073.1,0.608,640,489,509
42,2123.8,0.651,640,529,551
43,2174.5,0.614,640,497,519
44,2225.2,0.594,640,488,523
45,2275.9,0.597,640,501,522
46,2326.6,0.650,640,507,529
47,2377.3,0.599,640,505,531
48,2428.0,0.619,640,505,529
49,2478.7,0.629,640,498,520
50,2529.4,0.624,640,515,539
51,2580.0,0.612,640,497,518
52,2631.1,0.924,640,506,530
53,2681.7,0.614,640,502,534
54,2732.4,0.620,640,504,523
55,2783.1,0.659,640,496,517
56,2833.8,0.582,640,497,520
57,2884.5,0.633,640,498,534
58,2935.2,0.616,640,495,519
59,2985.9,0.607,640,497,519
```

</details>

### Classifying Xid 31 in saved logs

The original [#2143 report](https://github.com/nvdriver/nvdriver/issues/2143)
contains two `NVRM: Xid (PCI:…): 31,` records after one process exit.
Count each such record as an Xid 31, even if its message says it stopped no
channel. A later-format `NVRM: GPU …: another fault of a channel that its
Xid 31 stopped` line is a follow-up diagnostic, not another Xid record.
An `MMU_NACK` diagnostic is also separate from the Xid of the original fault.
The [offline log fixture](../tests/offline/test_rmapi_mmu_fault_line.py)
covers these distinctions. A fresh context succeeding is a separate outcome
from whether the original process exit logged an Xid.

## 3. Repeat it

- **Preemption:** the program source, the script and the evaluation are in [this comment on #2143](https://github.com/nvdriver/nvdriver/issues/2143#issuecomment-7988934302). Start `GPU=<index> ./preempt.sh OUTDIR`. It is about 20 s of load, and each kernel ends by itself after 3 s at most. For a run on nvdriver, obey the containment and recovery steps in that comment.
- **Load for the clock test:** `./v100test load 24 75`, 14 s idle, then `./v100test load 8 75`, with the same program. The second number is the temperature in °C at which it stops.
- **Clocks and rail:** send the two controls above each 100 ms on the subdevice handle of an RM client. They only read. The sizes are those of driver 575.57.08; examine them again for another driver.

## 4. Limits

- One card, one VBIOS, one session, in a virtual machine and with a desktop on the same card.
- GPC 1290 was not measured under load, because the driver raised the clock.
- No setting was changed. So these are the driver's own operating points and not a voltage curve.
- No voltage sensor was read.
