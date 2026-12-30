#!/usr/bin/env python3
"""Compare two CSV files written by tools/cuda_stride_sweep.c, pair by pair.

    python3 tools/compare_stride_sweeps.py A.csv B.csv
    python3 tools/compare_stride_sweeps.py A.csv B.csv --csv pairs.csv --expect-min-ratio 0.9

Each pair's value is the median of its repetitions. The ratio is B / A. The report gives the
run identity of both files, how many pairs agree within each tolerance, the median and range
of the ratio, the largest differences, and the same ratio scaled by the measured SM clock.

Clock scaling is conditional. The tool reads the SM clock before and after a run. When the two
readings of a file agree, the ratio is scaled by their mean. When they differ, the clock at
the time of a pair is not known, and it need not lie between the readings; the scaled ratio is
then printed once for each reading and never as one number.

--csv never writes to a file that is also A or B, by name, symlink or hard link.

Exit status: 0 done, 1 an --expect check failed, 2 the files cannot be compared or --csv names an input.
"""
import argparse
import csv
from fractions import Fraction
import math
import os
import sys
import tempfile

STEADY = 0.005   # readings within 0.5 % of each other count as one clock


def positive_midpoint(a, b):
    # Split only on overflow so tiny inputs retain normal rounding.
    total = a + b
    return total / 2 if math.isfinite(total) else a / 2 + b / 2


def positive_median(values):
    ordered = sorted(values)
    mid = len(ordered) // 2
    return ordered[mid] if len(ordered) % 2 else positive_midpoint(ordered[mid - 1], ordered[mid])


def load(path):
    """(header, {(span, stride): median}, {(span, stride): spread}) for the sweep section."""
    header, samples = {}, {}
    repetitions = None
    seen = {}
    with open(path, newline="") as stream:
        lines = [line.rstrip("\r\n") for line in stream]
    for line in lines:
        if line.startswith("# label="):
            header.setdefault("label", line[8:])
            continue
        if line.startswith("# gpu="):      # the GPU name has spaces
            header.setdefault("gpu", line[6:].split(" compute_capability=")[0])
        if line.startswith("# "):
            for item in line[2:].split():
                key, sep, value = item.partition("=")
                if key == "reps" and sep and key not in header:
                    try:
                        repetitions = int(value)
                    except ValueError as exc:
                        raise ValueError(f"{path}: invalid reps={value!r}; expected a positive integer") from exc
                    if repetitions < 1:
                        raise ValueError(f"{path}: invalid reps={value!r}; expected a positive integer")
                if sep:
                    header.setdefault(key, value)
    fields = next(csv.reader(line for line in lines if line and not line.startswith("#")), [])
    if len(fields) != len(set(fields)):
        raise ValueError(f"{path}: duplicate CSV column names")
    data = [line for line in lines if line and not line.startswith("#")]
    for row in csv.DictReader(data):
        if row.get("section") != "sweep":
            continue
        span_field = (row.get("span_bytes") or "").strip()
        if span_field.startswith("median Mreads/s ("):
            # A capture that also includes stderr can contain the textual summary.
            continue
        try:
            span = int(span_field)
        except ValueError:
            raise ValueError(f"{path}: invalid sweep span {span_field!r}") from None
        key = (span, int(row["stride_bytes"]))
        if None in row:
            raise ValueError(f"{path}: sweep row has extra CSV fields for pair {key}")
        rate_field = row.get("mreads_per_s")
        if rate_field is None:
            raise ValueError(f"{path}: sweep row is missing mreads_per_s for pair {key}")
        try:
            rate = float(rate_field)
        except ValueError as exc:
            problem = f"invalid mreads_per_s {rate_field!r}" if rate_field else "empty mreads_per_s"
            raise ValueError(f"{path}: sweep row has {problem} for pair {key}") from exc
        # A zero stride or rate would divide by zero later; NaN would pass every --expect check.
        if key[0] <= 0 or key[1] <= 0 or not math.isfinite(rate) or rate <= 0:
            raise ValueError(f"{path}: span {key[0]}, stride {key[1]}, rate {row['mreads_per_s']} is not a sweep row")
        if repetitions is not None:
            rep = int(row.get("rep") or "")
            indices = seen.setdefault(key, set())
            if not 0 <= rep < repetitions or rep in indices:
                raise ValueError(f"{path}: invalid or duplicate repetition {rep} for pair {key}")
            indices.add(rep)
        samples.setdefault(key, []).append(rate)
    for key, values in samples.items():
        if repetitions is not None and len(values) != repetitions:
            raise ValueError(f"{path}: pair {key} has {len(values)} samples, expected {repetitions}")
    if not samples:
        raise ValueError(f"{path} has no sweep rows")
    medians = {key: positive_median(values) for key, values in samples.items()}
    spreads = {key: (max(v) - min(v)) / medians[key] for key, v in samples.items()}
    return header, medians, spreads


def clocks(header):
    """(before, after) in MHz, or None when a reading is absent or is not a positive number."""
    try:
        pair = float(header["sm_mhz_before"]), float(header["sm_mhz_after"])
    except (KeyError, ValueError):
        return None
    return pair if all(math.isfinite(value) and value > 0 for value in pair) else None


def steady(pair):
    return pair is not None and abs(pair[1] - pair[0]) / pair[0] <= STEADY


def scale_ratio(value, clock_a, clock_b):
    product = value * clock_a
    if not all(map(math.isfinite, (value, clock_a, clock_b))) or (
        math.isfinite(product) and product >= sys.float_info.min
    ):
        return product / clock_b
    # Avoid losing a representable result in the intermediate multiplication.
    try:
        return float(Fraction(value) * Fraction(clock_a) / Fraction(clock_b))
    except OverflowError:
        return math.inf


def size(n):
    for unit, shift in (("GiB", 30), ("MiB", 20), ("KiB", 10)):
        if n >= 1 << shift and n % (1 << shift) == 0:
            return f"{n >> shift} {unit}"
    return f"{n} B"


def within(ratio, pct):
    """True when the ratio is inside 1 +/- pct percent, limits included.

    101 / 100 - 1 is 0.010000000000000009 in binary floating point, so a plain <= puts a
    ratio that is exactly on the limit outside it. The allowance is far below one part
    in the 4 or 5 decimal places the report and the CSV carry.
    """
    return abs(ratio - 1) <= pct / 100 + 1e-12


def summary(ratios, tolerances):
    values = sorted(ratios.values())
    lines = [f"pairs {len(values)}; B/A median {positive_median(values):.4f}, "
             f"range {values[0]:.4f} to {values[-1]:.4f}"]
    for pct in tolerances:
        count = sum(within(v, pct) for v in values)
        lines.append(f"  within {pct:g} %: {count} of {len(values)}")
    return lines


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("a")
    parser.add_argument("b")
    parser.add_argument("--within", default="1,2,5,10", help="tolerances in percent (default 1,2,5,10)")
    parser.add_argument("--top", type=int, default=10, help="largest differences to list (default 10)")
    parser.add_argument("--csv", help="write one row per pair to this file")
    parser.add_argument("--expect-min-ratio", type=float, help="fail if any pair's B/A is below this")
    parser.add_argument("--expect-within", metavar="PCT:COUNT",
                        help="fail unless at least COUNT pairs are within PCT percent")
    args = parser.parse_args(argv)
    if args.expect_min_ratio is not None and not math.isfinite(args.expect_min_ratio):
        parser.error("--expect-min-ratio must be finite")
    try:
        tolerances = [float(t) for t in args.within.split(",")]
        expect_within = None
        if args.expect_within is not None:
            pct, count = args.expect_within.split(":")
            expect_within = (float(pct), int(count))
    except ValueError:
        parser.error("--within takes numbers; --expect-within takes PCT:COUNT")
    if expect_within is not None and expect_within[1] < 0:
        parser.error("--expect-within COUNT must be nonnegative")

    csv_path = os.path.realpath(args.csv) if args.csv else None
    for name in (args.a, args.b):
        # A missing input is reported by load() below, not here.
        if csv_path and os.path.exists(csv_path) and os.path.exists(name) and os.path.samefile(csv_path, name):
            print(f"error: --csv {args.csv} is the same file as input {name}; refusing to overwrite it",
                  file=sys.stderr)
            return 2
    try:
        (ha, ma, sa), (hb, mb, sb) = load(args.a), load(args.b)
    except (OSError, ValueError, KeyError, TypeError) as error:   # unreadable, or not a sweep CSV
        print(f"error: {error}", file=sys.stderr)
        return 2
    if set(ma) != set(mb):
        print(f"error: the files hold different pairs ({len(set(ma) - set(mb))} only in A, "
              f"{len(set(mb) - set(ma))} only in B)", file=sys.stderr)
        return 2
    keys = sorted(ma)
    ratios = {key: mb[key] / ma[key] for key in keys}
    for (span, stride), ratio in ratios.items():
        if not math.isfinite(ratio) or ratio <= 0:
            print(f"error: B/A ratio out of range at span {size(span)}, stride {size(stride)}",
                  file=sys.stderr)
            return 2

    for name, header, spreads in (("A", ha, sa), ("B", hb, sb)):
        clock = clocks(header)
        clock_text = "not recorded" if clock is None else f"{clock[0]:.1f} -> {clock[1]:.1f} MHz"
        print(f"{name}: label={header.get('label', '?')} gpu={header.get('gpu', '?')} "
              f"complete={header.get('complete', '?')} SM clock {clock_text}"
              f"{'' if clock is None or steady(clock) else ' (moved during the run)'}; "
              f"largest repetition spread {max(spreads.values()) * 100:.2f} %")
    for key in ("grid", "loads_per_launch_min", "reps", "min_slots"):
        if ha.get(key) != hb.get(key):
            print(f"note: {key} differs: A {ha.get(key)}, B {hb.get(key)}")
    if "0" in (ha.get("complete"), hb.get("complete")):
        print("note: at least one run did not complete")

    print("\nB / A, million reads/s, not scaled")
    print("\n".join(summary(ratios, tolerances)))
    print(f"largest differences (of {len(keys)}):")
    for key in sorted(keys, key=lambda k: -abs(ratios[k] - 1))[:args.top]:
        print(f"  span {size(key[0]):>8}  stride {size(key[1]):>8}  addresses {key[0] // key[1]:>8}  "
              f"A {ma[key]:10.2f}  B {mb[key]:10.2f}  B/A {ratios[key]:.4f}")

    ca, cb = clocks(ha), clocks(hb)
    print("\nB / A scaled by the measured SM clock (aggregate reads per SM-clock tick)")
    if ca is None or cb is None:
        print("  not available: a file has no SM clock readings")
    else:
        for label_a, fa in ([("mean", sum(ca) / 2)] if steady(ca) else [("before", ca[0]), ("after", ca[1])]):
            for label_b, fb in ([("mean", sum(cb) / 2)] if steady(cb) else [("before", cb[0]), ("after", cb[1])]):
                scaled = {key: scale_ratio(value, fa, fb) for key, value in ratios.items()}
                print(f"  if A ran at its {label_a} reading ({fa:.1f} MHz) and B at its {label_b} reading ({fb:.1f} MHz):")
                print("  " + "\n  ".join(summary(scaled, tolerances)))
        if not (steady(ca) and steady(cb)):
            print("  A clock that moved was read only before and after the run. These are conditional values,")
            print("  not bounds: the clock during a pair may have been outside the two readings.")

    if args.csv:
        # Write a new file next to the output and rename it over the output, so an input that the
        # output name came to point at while the files loaded is never opened for writing. The
        # output path was resolved before loading, so a symlink is updated in place of its target.
        directory = os.path.dirname(csv_path)
        tmp_path = None
        try:
            with tempfile.NamedTemporaryFile("w", newline="", dir=directory, delete=False,
                                             prefix=".compare_stride_sweeps-", suffix=".tmp") as stream:
                tmp_path = stream.name
                out = csv.writer(stream)
                out.writerow(["span_bytes", "stride_bytes", "distinct_addresses", "a_mreads_per_s", "b_mreads_per_s",
                              "b_over_a", "a_spread", "b_spread"])
                for key in keys:
                    out.writerow([key[0], key[1], key[0] // key[1], ma[key], mb[key],
                                  ratios[key], sa[key], sb[key]])
            os.replace(tmp_path, csv_path)
            tmp_path = None
        except OSError as err:
            print(f"error: cannot write --csv {args.csv}: {err}", file=sys.stderr)
            return 2
        finally:
            if tmp_path is not None:
                try:
                    os.unlink(tmp_path)
                except FileNotFoundError:
                    pass
                except OSError as err:
                    print(f"warning: cannot remove temporary CSV {tmp_path}: {err}", file=sys.stderr)

    failed = []
    if (args.expect_min_ratio is not None or expect_within) and "0" in (ha.get("complete"), hb.get("complete")):
        failed.append("at least one run did not complete")
    if args.expect_min_ratio is not None and min(ratios.values()) < args.expect_min_ratio:
        worst = min(keys, key=lambda k: ratios[k])
        failed.append(f"B/A {ratios[worst]} at span {size(worst[0])}, stride {size(worst[1])} "
                      f"is below {args.expect_min_ratio}")
    if expect_within:
        count = sum(within(v, expect_within[0]) for v in ratios.values())
        if count < expect_within[1]:
            failed.append(f"{count} pairs within {expect_within[0]:g} %, expected at least {expect_within[1]}")
    for line in failed:
        print(f"EXPECTATION FAILED: {line}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
