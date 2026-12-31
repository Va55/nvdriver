# GV100 HBM2 publication comparison

Run `python3 tests/offline/test_compare_hbm2.py` to exercise the synthetic
lifecycle, peer card, measured zero, units and age boundaries. Use the same
comparison to replay archived or newly collected data with the kernel and
GPU offline.

```sh
python3 tools/compare_hbm2.py comparison.json > result.json
python3 tools/compare_hbm2.py --paired-capture saved-pair-probe.json > replay.json
```

The report retains all observations and includes the input digest, row verdicts
and counts. Exit status `0` requires at least one match and no rejections.
Status `1` indicates a rejection. Status `2` indicates invalid input or zero
matches. Check the individual counts to assess coverage.

## Version 1 JSON record

- The top-level object has `version: 1`, a `build` object identifying the
  commit and, when available, the diff and module digests, a `clock` describing
  the time base, and a `rows` array. Keep each build and evidence run in its own record.
- Each row describes one PCI function and read phase. Supply `board`, `bdf`
  (full PCI domain, bus, device and function), `phase`, `hwmon_poll_ms` (`0` or
  `500`), `evidence_tier`, `reference` and `output`. Use `reference: null` when
  the reference was skipped. Preserve separate `binding_id`, `runtime_id` and
  `gpu_id` when the probe measures them. Valid observations must carry the
  same identities as the row when these are supplied. Identities supplied by
  both readings must agree even if the row omits them. IDs are integers or
  nonempty strings. Sample IDs belong to the observations and may be reused
  in a later runtime.
- Each observation carries the actual `bdf`, `source`, `unit`, `state`, `value`,
  `evidence_tier` and `observed_at_ns`. Use `rm/0x2080853b/28` with `C` for
  the reference and `hwmon/temp3_input` with `mC` for the output. A valid
  observation has an integer value, including zero. A gap has `value: null` and
  includes the symbolic `errno` when one was returned. `unavailable` is the
  default state for `ENODATA`. Use `cold` when the first sample is known to
  be pending, `removed` for an absent node after detach, and `timed_out` for
  `ETIMEDOUT`. If an independent lifecycle observation predicts a gap, put its
  `expected_errno` on the row. A matching hwmon gap may have no reference
  or a well-formed reference gap, including a nonzero RM status. A valid
  temperature or malformed reference still rejects the row.
- Set `acquired_at_ns` only when acquisition time is known. It must use the
  same time base as `observed_at_ns`. If the source gives an earlier absolute
  `expires_at_ns`, keep it. For both supported poll settings the comparison
  uses a two-second age limit, at the hwmon observation, with expiry at the boundary. A copy of a sample
  carries its original acquisition time.
- Pair two values using the same `sample_id` on both observations, or keep
  `output_bracket_mc` as the two hwmon values that bracketed the reference
  read. For a bracket, both boundary readings must agree with the output.
  A crossing is unpaired and remains in the report. A matching bracket gives
  value agreement. Sample IDs, acquisition times and current runtime IDs give
  the additional lifetime evidence when the probe can record them.

The archived pair import uses the raw RM channel 28 reply and the captured
sysfs reads, including the before and after values where the probe recorded
them. It preserves probe-relative elapsed time without assigning an acquisition
time. Detach produces separate observations for the removed card and its peer.
If no board has been recorded for a BDF, the importer keeps that observation
with `board: null` and a capture error. Only that row is rejected.
Reader-only observations with no RM reply are unpaired unless the probe phase
independently requires a gap. A valid RM reply with missing hwmon output is a
rejection. Keep per-stack measurements as separate evidence for the reference
sensor and use this comparison to check publication of the aggregate reading.
