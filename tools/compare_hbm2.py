"""Compare saved GV100 HBM2 observations. This tool only reads its input file."""

import argparse
import hashlib
import json
import math
import re
from collections import Counter
from pathlib import Path

from nvdriver_status import BDF, ERRNO_NAMES, errno_state

RM = "rm/0x2080853b/28"
HWMON = "hwmon/temp3_input"
HWMON_TTL_NS = 2_000_000_000  # hwmon_poll_ms=0 or 500
GAP_STATES = {"cold", "unavailable", "stale", "removed", "denied", "unsupported", "missing_driver",
              "timed_out", "malformed", "error"}
DEVICE_IDS = ("binding_id", "runtime_id", "gpu_id")


def check(condition, reason):
    if not condition:
        raise ValueError(reason)


def reject_json_constant(_token):
    raise ValueError("non-standard JSON constant")


def parse_json_float(token):
    value = float(token)
    check(math.isfinite(value), "non-finite JSON number")
    return value


def timestamp(value):
    return type(value) is int and value >= 0


def validate_bdf(bdf):
    check(BDF.fullmatch(bdf) is not None, "invalid PCI address")


def validate_id(record, key):
    value = record.get(key)
    check(value is None or type(value) is int or (isinstance(value, str) and value), f"invalid {key}")


def validate_reading(reading, row, source, unit):
    check(reading["bdf"] == row["bdf"], f"{source}: wrong GPU")
    check(reading["source"] == source, f"{source}: wrong source")
    check(reading["unit"] == unit, f"{source}: wrong unit")
    check(reading["evidence_tier"] == row["evidence_tier"], f"{source}: wrong evidence tier")
    state, value = reading["state"], reading["value"]
    error = reading.get("errno")
    check(error is None or error in ERRNO_NAMES, f"{source}: invalid errno")
    if state == "valid":
        check(type(value) is int and error is None, f"{source}: invalid numeric reading")
    else:
        check(state in GAP_STATES and value is None, f"{source}: gap must carry null")

    observed = reading["observed_at_ns"]
    acquired = reading.get("acquired_at_ns")
    deadline = reading.get("expires_at_ns")
    check(timestamp(observed), f"{source}: invalid observation time")
    check(acquired is None or (timestamp(acquired) and acquired <= observed),
          f"{source}: invalid acquisition time")
    check(deadline is None or (timestamp(deadline) and (acquired is None or acquired < deadline)),
          f"{source}: invalid source deadline")
    validate_id(reading, "sample_id")
    for key in DEVICE_IDS:
        validate_id(reading, key)
        if row.get(key) is not None and state == "valid":
            check(reading.get(key) == row[key], f"{source}: wrong or retired {key}")


def is_expired(reading, observed, *, shared_sample=False):
    acquired = reading.get("acquired_at_ns")
    if acquired is None and shared_sample:
        # The shared sample was acquired no later than this reference read.
        acquired = reading["observed_at_ns"]
    deadline = reading.get("expires_at_ns")
    return ((acquired is not None and observed - acquired >= HWMON_TTL_NS)
            or (deadline is not None and observed >= deadline))


def compare_row(row):
    """Return a verdict and its reason for one paired or unpaired observation."""
    check(not row.get("capture_error"), row.get("capture_error"))
    ref, out = row.get("reference"), row["output"]
    validate_bdf(row["bdf"])
    check(row["hwmon_poll_ms"] in (0, 500) and type(row["hwmon_poll_ms"]) is int,
          "unsupported HBM2 age policy (expected polling 0 or 500 ms)")
    for key in DEVICE_IDS:
        validate_id(row, key)
    validate_reading(out, row, HWMON, "mC")
    if ref is not None:
        validate_reading(ref, row, RM, "C")
        for key in DEVICE_IDS:
            ref_id, out_id = ref.get(key), out.get(key)
            if ref_id is not None and out_id is not None:
                check(ref_id == out_id, f"reference and output disagree on {key}")

    expected_errno = row.get("expected_errno")
    if expected_errno is not None:
        expected_states = {"ENODATA": {"cold", "unavailable"}, "ENOENT": {"removed"}}.get(expected_errno)
        check(expected_states is not None, "invalid lifecycle errno")
        if ref is not None:
            check(ref["state"] != "valid", "lifecycle gap has a valid source")
            check(ref["state"] != "malformed", "malformed lifecycle reference")
        check(out["state"] in expected_states and out.get("errno") == expected_errno,
              f"expected lifecycle gap {expected_errno}")
        return "unavailable", "expected lifecycle gap"

    if ref is not None:
        check(ref["state"] in {"valid", "unavailable"}, f"reference failed ({ref['state']})")
    check(out["state"] in {"valid", "cold", "unavailable", "stale"}, f"output failed ({out['state']})")
    observed = out["observed_at_ns"]
    output_expired = is_expired(out, observed)
    if out["state"] == "valid":
        check(not output_expired, "stale output")
    if ref is None:
        return "unpaired", "reference not observed"
    if ref["state"] == "unavailable":
        check(out["state"] in {"unavailable", "cold"} and out.get("errno") == "ENODATA",
              "missing source should return ENODATA")
        return "unavailable", "source sample unavailable"

    ref_sample, out_sample = ref.get("sample_id"), out.get("sample_id")
    shared_sample = ref_sample is not None and ref_sample == out_sample
    if is_expired(ref, observed, shared_sample=shared_sample) or (shared_sample and output_expired):
        check(out["state"] in {"unavailable", "stale"} and out.get("errno") == "ENODATA",
              "stale source should return ENODATA")
        return "unavailable", "source sample expired"
    check(out["state"] == "valid", "valid source but hwmon returned no sample")

    if ref_sample is not None and out_sample is not None:
        check(shared_sample, "output belongs to a different sample")
        ref_acquired, out_acquired = ref.get("acquired_at_ns"), out.get("acquired_at_ns")
        check(ref_acquired is None or out_acquired is None or ref_acquired == out_acquired,
              "one sample has different acquisition times")
        acquired = ref_acquired if ref_acquired is not None else out_acquired
        check(acquired is None or acquired <= min(ref["observed_at_ns"], out["observed_at_ns"]),
              "sample was acquired after the earlier observation")
    else:
        bracket = row.get("output_bracket_mc")
        if bracket is None:
            return "unpaired", "no common sample ID or hwmon bracket"
        check(len(bracket) == 2 and all(type(value) is int for value in bracket), "invalid hwmon bracket")
        if bracket[0] != bracket[1]:
            return "unpaired", "hwmon changed across the reference read"
        check(out["value"] == bracket[0], "output disagrees with its hwmon bracket")

    check(out["value"] == 1000 * ref["value"], "hwmon differs from RM channel 28 after C to mC conversion")
    return "matched", "same HBM2 temperature"


def compare_record(record):
    check(type(record["version"]) is int and record["version"] == 1, "unsupported comparison version")
    check(isinstance(record["build"], dict) and record["build"] and isinstance(record["clock"], str)
          and record["clock"] and isinstance(record["rows"], list) and record["rows"],
          "comparison needs build provenance, a clock and at least one row")
    results = []
    counts = Counter({verdict: 0 for verdict in ("matched", "unavailable", "unpaired", "rejected")})
    for raw in record["rows"]:
        row = raw if isinstance(raw, dict) else {"invalid_row": raw}
        try:
            verdict, reason = compare_row(row)
        except (KeyError, TypeError, ValueError) as exc:
            verdict, reason = "rejected", str(exc)
        counts[verdict] += 1
        results.append({**row, "verdict": verdict, "reason": reason})
    return {**record, "rows": results, "counts": {"total": len(results), **counts}}


def archive_reading(row, source, unit, value, state, error=None):
    reading = {key: row[key] for key in ("bdf", "evidence_tier", "observed_at_ns")}
    reading.update(source=source, unit=unit, value=value, state=state)
    if error is not None:
        reading["errno"] = error
    return reading


def archive_hwmon(row, value):
    if type(value) is int:
        return archive_reading(row, HWMON, "mC", value, "valid")
    if not isinstance(value, str) or value not in ERRNO_NAMES:
        return {**archive_reading(row, HWMON, "mC", None, "malformed"), "raw_output": value}
    # In a detach capture ENOENT identifies a retired device.
    state = "removed" if value == "ENOENT" else errno_state(value, "error")
    return archive_reading(row, HWMON, "mC", None, state, error=value)


def archive_reference(row, rm):
    if rm is None:
        return None
    check(rm["command"] == "0x2080853b", "unexpected archive RM command")
    channels = rm["channel"]
    check(isinstance(channels, dict), "archive RM channels must be a JSON object")
    channel = channels.get("28")
    value = None
    if int(rm["status"], 16):
        state = "error"
    elif channel is None or channel["valid"] == 0 or not int(rm["mask"], 16) & (1 << 28):
        state = "unavailable"
    else:
        raw = channel["celsius"]
        check(channel["valid"] == 1 and type(raw) in (int, float) and int(raw) == raw,
              "archive channel 28 should carry whole Celsius")
        value, state = int(raw), "valid"
    return {**archive_reading(row, RM, "C", value, state), "rm_status": rm["status"]}


def import_paired_capture(capture):
    """Normalize saved pair-probe JSON without assigning unrecorded sample ages."""
    config = capture["config"]
    poll = re.search(r"(?:^|\s)hwmon_poll_ms=(\d+)(?:\s|$)", config["modparams"])
    check(poll is not None, "archive lacks a recorded hwmon_poll_ms")
    build = {"commit": config["tree"]["head"], "diff_sha256": config["tree"]["diff_sha256"],
             "module_sha256": capture["rust_module"]["sha256"]}
    rows = []
    cards = {}
    for index, sample in enumerate(capture["sample"]):
        phase = sample["phase"]
        rm = sample.get("rm")
        reply_error = None
        if "card" in sample and "bdf" in sample:
            cards[sample["bdf"]] = sample["card"]
        if "hwmon" in sample:
            check(isinstance(sample["hwmon"], dict), "archive hwmon must be a JSON object")
            observations = [(sample["bdf"], sample["hwmon"].get("temp3_input"))]
        elif phase == "after_stop":
            observations = [(sample["bdf"], sample["temp3_input"]),
                            (sample["peer_bdf"], sample["peer_temp3_input"])]
        elif "rm" in sample:
            validate_bdf(sample["bdf"])
            observations = [(sample["bdf"], None)]
            if rm is None:
                reply_error = "malformed pair: RM reply is null without hwmon output"
        else:
            continue  # identity, trace, workload verification and other non-observation events
        elapsed = sample["elapsed_ms"]
        check(type(elapsed) in (int, float) and math.isfinite(elapsed) and elapsed >= 0, "invalid archive elapsed_ms")
        scaled = elapsed * 1_000_000
        check(math.isfinite(scaled), "invalid archive elapsed_ms")
        observed = round(scaled)
        for bdf, value in observations:
            board = cards.get(bdf)
            row = {"capture_index": index, "board": board, "bdf": bdf,
                   "test": sample["test"], "phase": phase, "evidence_tier": "archived-replacement-hardware",
                   "hwmon_poll_ms": int(poll[1]), "observed_at_ns": observed}
            row["output"] = archive_hwmon(row, value)
            try:
                row["reference"] = archive_reference(row, rm)
                if "temp3_before_rm" in sample or "temp3_after_rm" in sample:
                    row["output_bracket_mc"] = [sample["temp3_before_rm"], sample["temp3_after_rm"]]
                check(board is not None, f"unknown board for {bdf}")
            except (KeyError, OverflowError, TypeError, ValueError) as exc:
                row["capture_error"] = f"malformed pair: {exc}"
            if reply_error is not None:
                row["capture_error"] = reply_error
            if phase == "after_stop" and bdf == sample["bdf"]:
                row["expected_errno"] = "ENOENT"
            initial_cold = phase == "before_attach" and (
                sample["test"] == "warm-quadro" or (sample["test"] == "warm-tesla" and board == "tesla")
            )
            if phase == "after_rebind_before_open" or initial_cold:
                row["expected_errno"] = "ENODATA"
            rows.append(row)
    return {"version": 1, "build": build, "clock": "probe-relative elapsed nanoseconds (per test)", "rows": rows}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("record", type=Path, help="versioned comparison JSON or saved paired capture")
    parser.add_argument("--paired-capture", action="store_true", help="import the archived pair-probe JSON format")
    args = parser.parse_args()
    try:
        raw = args.record.read_bytes()
        data = json.loads(raw, parse_constant=reject_json_constant, parse_float=parse_json_float)
        record = import_paired_capture(data) if args.paired_capture else data
        report = compare_record(record)
        report["input_sha256"] = hashlib.sha256(raw).hexdigest()
        encoded = json.dumps(report, indent=2, allow_nan=False)
    except (KeyError, TypeError, ValueError, OverflowError, OSError, RecursionError) as exc:
        parser.exit(2, f"invalid comparison input: {exc}\n")
    print(encoded)
    if report["counts"]["rejected"]:
        return 1
    return 0 if report["counts"]["matched"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
