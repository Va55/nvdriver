# Status consumer fixture v1

`nvdriver_status_v1.json` is a synthetic corpus for the headless status reader,
GUI, and redacted field report. Each case has an `id`, an `input` for offline
replay, and a normalized `sample` that a consumer can use directly. The v1 corpus
uses UTF-8 JSON, is limited to 64 KiB and 32 cases, and has unique case IDs.

## Sample records

| Field | Meaning |
| --- | --- |
| `bdf` | Full lowercase PCI domain, bus, slot and function, including leading zeros. |
| `source` | Stable logical sensor source. These cases use `hwmon/temp3_input` for HBM2 temperature. |
| `unit` | `mC` means millidegrees Celsius, the unit of the hwmon file. |
| `state` | `valid`, `cold`, `unavailable`, `denied`, `unsupported`, `stale`, `malformed`, `missing_driver`, `removed` or `timed_out`. |
| `value` | An integer for `valid`, including a measured zero. Every other state carries JSON `null` and renders as a gap. |
| `evidence_tier` | `synthetic` for every observation here. |
| `observed_at_ns` | Time of the observation in nanoseconds relative to the synthetic replay origin. |
| `acquired_at_ns` | Optional known acquisition time on the same clock, at or before observation. Omit it when unknown. |
| `errno` | Optional symbolic Linux read error, preserved when the fixture includes one. |

Integer fields stay within JSON's interoperable exact range of ±(2⁵³ − 1),
with nonnegative timestamps. The `bare_enodata`, `cold`, and `stale_known_age`
cases share `ENODATA`. Only the last two have independent context for a more
specific label. An observation of stale data carries neither a value nor the
previous sample's acquisition time. `missing_driver` covers an unloaded module
and a PCI device whose binding is owned by another driver.

## Replay inputs

The synthetic tree defaults to a loaded `nvidia_rs` module and two identical
devices with different PCI domains. The peer sorts first by hwmon index and
offers a distinct temperature. `module_loaded`, `binding`, `peer_binding`, and
`hwmon_index` override this topology. A null binding leaves a PCI function
unbound. `foreign_hwmon` adds another hwmon device on the target PCI function
with a different name and value. A `text` input populates the target sensor file.
A scripted `errno` fails the target read. When both fields are absent, the sensor file is missing.
The reader requests at most 65 bytes to check the 64-byte limit for the
decimal temperature payload, including its newline.

`before_first_sample`, `previous_acquired_at_ns` plus `freshness_limit_ns`,
`abi_supported`, and `resume_counts` supply independent context for the replay.
They model known facts about the session or source ABI. These fields describe
the fixture inputs and do not name new sysfs attributes. A change between the
two resume counts invalidates the reading. `acquired_at_ns` in the input supplies
a known producer time for a valid sample.

`cold` and `stale` are consumer-side labels. The headless reader keeps no session
memory, so for these inputs it reports the raw `ENODATA` gap as `unavailable`.
The replay test checks that real outcome. The fixture's `before_first_sample`,
`previous_acquired_at_ns` and `freshness_limit_ns` inputs are context for a
consumer that keeps state across reads.
