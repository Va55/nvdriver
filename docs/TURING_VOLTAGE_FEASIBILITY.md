# Turing Voltage Control Feasibility (TU102 / GSP-RM 580.178.04)

Scope: can `nvdriver` control core or memory voltage directly on Turing (TU10x/TU11x)
through the public RM control surface of the 580.178.04 GSP-RM stack this tree boots?
This note answers that question and records the read-only voltage telemetry that is
in scope. It adds no code, no module parameter, and no hardware write path.

## Conclusion

**No.** `nvdriver` must not attempt direct core or memory voltage control on Turing
through GSP-RM 580.178.04, and no such control exists in the public interface.

What is in scope without explicit hardware approval:

- read-only voltage telemetry parity: the VBIOS voltage table and PWM voltage device,
  the discovered primary rail (see below), and hwmon `in0_input` (millivolts);
- indirect effects through controls that already exist: GPU clock locks, the board
  power limit, and clock-domain V/F offsets (on this board the V/F offset bounds are
  `[0, 0]`).

Anything that changes voltage limits or levels is out of scope for normal driver
behaviour: it requires either a driver-supplied VBIOS/limit override (research path,
live run needs user approval) or raw PMU/voltage-controller register access (also requiring approval,
and not acceptable as a normal feature).

## Why

- `[header]` The public RM control headers at 580.178.04 and 620.73.04 expose no
  voltage setpoint command. `ctrl2080volt.h` contains only includes (board object /
  PMU monitor); `ctrl2080clkavfs.h` only board-object and voltage includes;
  `ctrl2080pmgr.h` only `GET_MODULE_INFO`; the clock headers expose PMU monitor
  sampling. The GSP-RM clock-domain V/F controls used by this driver
  (`0x2080_9029` / `0x2080_9030` / `0x2080_d031`) expose GPU and memory clock delta
  domains only; the `GET_INFO` descriptor scan found no voltage domain.
- `[header/doc]` NVML has no voltage setter or getter: its public API covers clocks,
  power, fan and temperature thresholds only. Private NVAPI/RM interfaces used by
  community voltage and V/F-curve tools are not documented public headers; deriving
  their per-architecture layouts would not be clean-room.
- `[doc]` On Turing under `nvdriver` the GPU is driven by GSP-RM 580.178.04
  (`gsp_tu10x.bin`). GSP-RM owns PMU/DVFS/clock/voltage decisions; the host sees only
  the exported RM control surface and the GSP-RM RPC transport. The V/F curve and
  voltage policy live in closed signed firmware plus VBIOS data tables, and no public
  header defines a GSP-RM voltage setpoint control.
- `[O]` On this board (TU102 Quadro RTX 6000, VBIOS 90.02.4A.00.02) the runtime V/F
  offset control `0x2080_9029` returns delta bounds of `[0, 0]` kHz for both GPU and
  memory clock domains; there is no voltage offset or limit domain in the reply
  (observed on the test guest). `nvmlDeviceSetGpcClkVfOffset` / `SetMemClkVfOffset` reject
  non-zero offsets (NVML rc 999) and `nvmlDeviceSetClockOffsets` returns rc 3
  (Not Supported) on stock 580 and on `nvdriver`.
- `[A]` Read-only voltage telemetry already present in this tree:
  - VBIOS parsers, all pure functions over an in-memory VBIOS image (the hwmon path below
    does not use them):
    - `src/nvidia/src/gpu/rom_bit.rs` locates the BIT structure and its tokens.
    - `src/nvidia/src/gpu/vbios_voltage_map.rs` parses the version `0x20` voltage map table
      that BIT `'P'` version 2 data dword 8 points at: the header, and each entry's mode,
      coefficients and min/max limits.
    - `parse_volt_config` in `src/nvidia/src/gpu/gv100_pmu_tables.rs` parses the voltage
      rail and device tables (BIT `'P'` offsets `0x68` and `0x6c`): PWM period from the PWM
      frequency, min/max/base and boot microvolts, and offset scale. Its scope is GV100.
  - `src/nvidia/src/gpu/hwmon_telemetry.rs` picks the primary rail from
    `0x2080_b201` (`NV2080_CTRL_CMD_VOLT_RAILS_GET_INFO`): the first rail reported in the
    logic domain or, if none is, the lowest-numbered rail. Once a GPU reports
    a logic rail, hwmon keeps that selection and its polling mask until another
    reply identifies a logic rail or the GPU runtime ends. It mirrors
    `0x2080_b202` (`VOLT_RAILS_GET_STATUS`) into the hwmon sample; the Linux adapter
    (`kernel-open/nvidia/hwmon_adapter.c`) publishes `in0_input` in millivolts. The
    attribute exists whenever the hwmon device is registered, valid reading or not: a read
    returns `-ENODATA` when there is no valid, fresh rail sample, so monitoring software
    must check the read result, not whether the file exists. This is a read-only mirror of
    what stock userspace
    queries; it writes nothing.
  - The legacy GV100 PWM duty path (`gm107_p0_boost` / `gv100_p0_boost` /
    `pmu_volt`) is GV100-only and is not reachable on GSP-RM Turing.
- `[inferred]` Changing voltage on this card would require one of: private
  NVAPI/RM controls absent from public headers (not clean-room); a signed-firmware or
  VBIOS data-table override accepted by GSP-RM (the 580 GSP init interface has no
  override field; newer 620 adds one, and 620 GSP-RM bring-up on TU102 is a separate
  topic); or raw PMU/voltage-controller register writes (requiring approval, with brick and
  instability risk). None belongs in this spec's code.

## Read-only telemetry parity

The read-only surfaces to compare between stock 580.178.04 and `nvdriver` on the same
card are:

1. `nvidia-smi -q` voltage-related fields and the dedicated
   `nvidia-smi -q -d VOLTAGE` output. The full `nvidia-smi -q` capture on this board
   (stock `nvidia-smi -q` capture, matched 580 userspace) contains no Voltage section
   and reports `0 Invalid Argument`; the dedicated `-d VOLTAGE` capture is recorded in
   the live result below.
2. hwmon `in0_input` (millivolts) from both drivers at idle and during a short
   `cudaload` fp32 run. `nvdriver` publishes `in0_input` from the primary rail
   (the logic-domain rail if one is reported, otherwise the lowest-numbered one) of
   `0x2080_b201`/`0x2080_b202`; whether stock exposes a comparable
   reading was not established here.
3. The VBIOS voltage table range (min/max/base microvolts, PWM vs GPIO mode, PWM
   frequency) compared with the live PWM voltage reading and the `nvidia-smi`
   voltage/power fields where present.

Live capture result (read-only, TU102 Quadro RTX 6000 in a VFIO guest, matched
580.178.04 modules and userspace, fan 98-100 %, `-pm 1`, `-pl 220` 220 W cap,
2026-12-18): both arms were measured at idle and during a 4 s `cudaload` fp32 run
(4 GiB) in the same window.

- `nvidia-smi -q -d VOLTAGE` prints the NVSMI log header and the GPU header only
  (no voltage fields) and exits 0 on **both** stock 580.178.04 and `nvdriver`
  (`nvidia_rs.ko`, matched 580.178.04 modules and userspace). The full
  `nvidia-smi -q` output likewise has no Voltage section on either arm, with the
  same field set, 0 `Invalid Argument` and 68 `N/A` rows.
- `/sys/class/hwmon` is absent in this guest kernel for both arms (stock 580.178.04
  and `nvdriver`), so no hwmon `in0_input` exists to compare in this guest. This is a
  property of the guest kernel's hwmon class, not a missing driver field; the
  `nvdriver` hwmon `in0_input` path described above remains available on kernels
  that provide hwmon.
- No missing or extra `nvidia-smi` voltage field appeared in either arm, so no follow-up
  spec is needed for `nvidia-smi` on this board. This conclusion does not cover hwmon
  `in0_input` parity or the VBIOS-range comparison with a live reading (items 2 and 3
  above): neither was measured. No voltage setter exists in either arm's NVML surface.
- The 4 s load ran at 49 C / 220.7 W (stock, P2 / 6500 MHz, 16079.7 GFLOPS) and
  51 C / 224.1 W (`nvdriver`, P0 / 7000 MHz, 16010.6 GFLOPS), 0 Xid/BUG/Oops, with
  clean unload and stock restore.

## Out of scope / no fake handlers

- `nvmlDeviceSetClockOffsets` with `SM` / `VIDEO` clock types and any voltage-limit
  API are out of scope. `nvdriver` returns the same status as stock 580 for the
  controls those calls reach; no echo or stub handler is added for a voltage setter.
- No voltage write, no VBIOS/firmware/PMU write, no raw register access, no new
  module parameter. Any future voltage experiment needs separate approval with explicit
  user approval and must not be added proactively.

## Measurement plan (completed read-only; no approval needed)

1. Stock 580.178.04 arm: fan 98-100 %, `-pm 1`, `-pl 220`; captured
   `nvidia-smi -q -d VOLTAGE`, full `nvidia-smi -q`, hwmon `in0_input` (if any), and
   clocks/power/temperature at idle and during a 4 s `cudaload fp32` run.
2. `nvdriver` arm: clean unload, load `nvidia_rs.ko`, same setup; captured the same
   outputs at idle and during the same 4 s load; logged temperature, power, Xid.
3. Diff: same presence/absence of fields on both arms (no voltage fields in
   `-d VOLTAGE`; no hwmon class in this guest kernel for either driver); 0 Xid; clean
   unload and stock restore. No missing `nvidia-smi` field was found, so no follow-up
   spec is opened for it. hwmon `in0_input` parity and the VBIOS-range comparison remain
   unmeasured.
