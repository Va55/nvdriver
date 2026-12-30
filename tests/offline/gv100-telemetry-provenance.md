# GV100 PCIe clock and voltage provenance

Run the host fixture with `python3 -B tests/offline/test_pmu_volt_rail_status.py -v`.
It reuses the scripted PMU transport and the production worker tick extracted by
the PMU fixture. It captures the worker's voltage argument at the RM boundary,
then runs the production `GpuFacts` voltage selector and Rust hwmon encoder.
It also runs the NAFLL request decoder and the factory HBM session survey.
The register fixtures and synthetic counter samples require no GPU.

| Reading | Producer and scale | What it establishes |
| --- | --- | --- |
| GPC request readback | BAR0 `0x132a58[12:4]`, GV100 NDIV × 7,500 kHz | The production telemetry path feeds this request to `GpuFacts.live_gpc_khz` and hwmon `gpc_clock_mhz` (integer kHz ÷ 1,000). RM `0x20809004` currently copies the same value into GPCCLK actual, target and result fields. Those fields give one source. |
| GPC after the PLL divider | NAFLL `0x132a04[21:16]`, divide the request-derived kHz by PLDIV | The divider test holds the 1,290,000 kHz request constant. PLDIV 1 yields 1,290,000 kHz and PLDIV 2 yields 645,000 kHz. Current telemetry still uses the request. |
| GPC slowdown and independent clock | `0x20180[5:0]` is slowdown status. A separately timed GPC-domain counter can supply cycles per millisecond in kHz. | The synthetic active case retains a 1,290 MHz request and supplies a separate 430 MHz count. The fixture makes no assumption about the active slowdown encoding's frequency ratio. An actual GPC value requires a qualified independent source. |
| HBM2 PLL readback | Locked, matching FBPA PLL words at `0x903c98 + 0x4000 × site`, 27,000 × NDIV ÷ (MDIV × PLDIV) kHz | The factory session replays 877,500 kHz for Tesla V100 PCIe and 850,500 kHz for Quadro GV100, encoded as 877 and 850 MHz in hwmon. A mismatched site leaves the surveyed clock unknown. A synthetic 36-bit counter delta supplies separate comparison data, including a wrap. A live rate needs a timed counter on the same device with its domain and scale checked. |
| PMU-confirmed logic rail | `UNIT_VOLT` `0x0e/0x04` GET reply `voltageuV` at `+0x10`, cached in µV | The worker can cache the lower endpoint of a corroborated PMU/VID interval. RM prefers the confirmation to VID and truncates it to mV for `in0_input`. A halt ends confirmation authority. |
| VID | BAR0 `0x20340/0x20344` period/duty, 12 bits each, converted by the standard GV100 PWM scale | The archived pair `0xa0/0x43` yields the programmed 718,750 µV setting, exposed as 718 mV if selected. Pending PWM supplies no new sample and allows the prior hwmon entry to age. Invalid PWM requests immediate invalidation when no confirmation is accepted. |
| Sensed logic voltage | A separately identified ADC-sensed field or instrument, with its own µV scale and acquisition time | This fixture has no such input for the PCIe boards. Keep it unavailable. `VOLT_RAIL_GET_VOLTAGE` confirmation, bare VID, and a board-input shunt reading each have their own provenance. |

The factory input words come from an archived replacement-driver VFIO diagnostic.
Both boards had PLDIV 1 and zero slowdown in that capture. In 16 complete Tesla
rows across idle, copy and recovery, the readbacks agree with the reported 1,290 MHz GPC, 877 MHz HBM2
and 718 mV. Two complete Quadro idle rows agree with 1,290 MHz GPC, 850 MHz HBM2
and 750 mV. The divider-2 input, positive slowdown, timed counter inputs and
fault transitions are synthetic. The factory archive supplies no contemporaneous independent
GPC count, qualified HBM rate pair or identified logic-rail ADC sample for these
cases.

[#4540](https://github.com/nvdriver/nvdriver/pull/4540) adds a VBIOS-backed
clock-domain control for Pascal Tesla P4/P40. Its control fields do not supply a
GV100 measured clock. [SD-286](../../docs/STOCK_DIVERGENCES.md#sd-286-620-userspace-on-gsp-rm-580-reads-a-clocks-target-as-its-actual-clock)
documents a GSP compatibility case where a target is placed in an actual-clock
field. It is separate from the PCIe GV100 CPU-RM path.

## Halt regression

The fixture first verifies a 750,000 µV confirmation while the PMU is usable.
It then checks these publication boundaries.

- Queue service detects a valid halt before telemetry. The first affected
  publication is on that same tick. Zero, bus-error and PRI-fault CPUCTL words
  exercise the negative cases.
- A fan query detects a halt after that tick's publication. The sample before
  detection still has the old confirmation. The halt immediately invalidates
  hwmon for that GPU, before the next tick can publish a fresh VID setting.

The assertions require the next publication to fall back to 718 mV for
settled VID or request immediate invalidation for invalid VID. Pending VID
supplies no new sample. The hwmon C fixture checks that pending VID can keep a
fresh reading within its expiry window, cannot revive a revoked reading, and
leaves a peer GPU's voltage available while the affected worker stops and
restarts.
