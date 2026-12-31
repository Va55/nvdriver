#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Regenerate the Markdown index and optional comparison of shared driver benchmarks offline."""

import argparse
from html import escape
from pathlib import Path
from urllib.parse import quote

import driver_bench as bench
from driver_bench_llm import DISCLAIMER
from driver_bench_share import architecture
from evidence_json import loads

ROOT = Path(__file__).resolve().parents[1] / "benchmarks" / "results"
HEADLINES = {
    "CUDA init": "init_us",
    "3 GiB first touch": "vram_3072_mib_first_touch_us",
    "Pinned H2D": "pinned_h2d_gbps",
    "Pageable D2H": "pageable_d2h_gbps",
    "CUDA tg128": "llm_cuda_tg128_tps",
    "Vulkan tg128": "llm_vulkan_tg128_tps",
}


def read_bundle(path):
    bundle = loads(path.read_text(encoding="utf-8"))
    if not isinstance(bundle, dict) or type(bundle.get("schema")) is not int or bundle["schema"] != 1:
        raise ValueError("unsupported shared result schema")
    runs = bundle.get("runs")
    if not isinstance(runs, list) or len(runs) not in (1, 2):
        raise ValueError("expected one or two runs")
    for run in runs:
        bench.validate(run)
    effect = bench.number(bundle.get("min_effect_pct", bench.DEFAULT_MIN_EFFECT), "minimum effect", positive=False)
    if effect < 0:
        raise ValueError("invalid minimum effect")
    context = bundle.get("comparison")
    if context is not None and (not isinstance(context, dict)
                                or type(context.get("hardware_mismatch")) is not bool
                                or not isinstance(context.get("llm_mismatches"), list)
                                or any(backend not in ("cuda", "vulkan") for backend in context["llm_mismatches"])):
        raise ValueError("invalid comparison context")
    if len(runs) == 2 and context is not None:
        # Keep differences found before redaction (such as PCI addresses),
        # but a stale saved comparison cannot override the captures themselves.
        visible = bench.comparison_context(*runs)
        context["hardware_mismatch"] |= visible["hardware_mismatch"]
        context["llm_mismatches"] = sorted(set(context["llm_mismatches"]).union(visible["llm_mismatches"]))
    return runs, effect, context


def read_bundles(root):
    for path in sorted(root.rglob("*.json")):
        try:
            runs, effect, context = read_bundle(path)
        except (ValueError, KeyError, TypeError) as exc:
            raise ValueError(f"{path}: {exc}") from exc
        yield path.relative_to(root), runs, effect, context


VERSION_NOTE = ("A and B report different NVIDIA driver versions, so they used different userspace "
                "libraries, and the comparison does not isolate the kernel driver.")


def versions_differ(a, b):
    left, right = (run["driver"].get("nvrm_version") for run in (a, b))
    return left != right


def partial_samples(entry):
    count = sum("value" in trial for trial in entry["trials"])
    return f"partial {count}/{entry['requested']}"


def render(root, bundles=None):
    lines = ["# Community driver benchmark results", "",
             "Each row is one capture. Values are medians. An em dash indicates a missing measurement.",
             "Verdict counts apply to the B/A comparison and appear on the candidate row.", "",
             "| GPU | Architecture | Driver | " + " | ".join(HEADLINES) +
             " | Better | Worse | Within noise | Result |",
             "| --- | --- | --- |" + " ---: |" * (len(HEADLINES) + 3) + " --- |"]
    cache_note = version_note = False
    for path, runs, effect, context in read_bundles(root) if bundles is None else bundles:
        try:
            counts = None
            mismatch = False
            if len(runs) == 2:
                rows = bench.metric_comparison(*runs, effect, context)
                counts = bench.verdict_counts(rows)
                cache_note |= any(verdict == "not comparable" for _, verdict in rows.values())
                mismatch = versions_differ(*runs)
                version_note |= mismatch
            for index, run in enumerate(runs):
                driver = run["driver"]
                tag = ("A", "B")[index] if counts is not None else "single"
                label = " ".join(str(driver[key]) for key in ("module", "nvrm_version") if driver[key])
                cells = [bench.escape_md(driver["device_name"] or "unknown"),
                         architecture(driver), bench.escape_md(label or "unknown")]
                failed = bench.failed_worker_metrics(run["worker_errors"])
                for name in HEADLINES.values():
                    entry = run["metrics"].get(name)
                    if not entry or not entry["stats"]:
                        cells.append("—")
                        continue
                    value = bench.human_value(entry["stats"]["median"], entry["unit"])
                    if entry["status"] == "partial":
                        value += f" ({partial_samples(entry)})"
                    if name in failed:
                        value += " (worker failed)"
                    cells.append(value)
                cells.extend(str(counts[key]) if tag == "B" else "—"
                             for key in ("better", "worse", "within noise"))
                cells.append(f"[{tag}]({quote(path.as_posix())})" + (" †" if tag == "B" and mismatch else ""))
                lines.append("| " + " | ".join(cells) + " |")
        except (ValueError, KeyError, TypeError) as exc:
            raise ValueError(f"{root / path}: {exc}") from exc
    if version_note:
        lines.extend(("", f"† {VERSION_NOTE}"))
    if cache_note:
        lines.extend(("", f"*{bench.escape_md(bench.LLM_LOAD_CACHE_NOTE)}*"))
    return "\n".join(lines) + "\n"


def trial_reason(problem, run, case):
    code = problem["code"]
    if code == "user_skipped":
        settings = {"skip": [], "module_cycle": False, **run["settings"]}
        reason = bench.selection_reason(argparse.Namespace(**settings), case) if case else None
        return f"skipped: {reason or 'disabled by run settings'}"
    if code == "suite_stopped" and run.get("stop"):
        return f"run stopped: {bench.describe(run['stop'])}"
    reason = bench.describe(problem)
    return reason if problem["source"] == "cuda" else f"skipped: {reason}"


def unavailable_reason(entry, run, case):
    if entry is None:
        stop = run.get("stop")
        return f"missing measurement after run stopped: {bench.describe(stop)}" if stop else "missing measurement"
    if entry["status"] == "partial":
        return f"{partial_samples(entry)} samples"
    if entry["status"] == "skipped":
        return " / ".join(sorted({trial_reason(trial["error"], run, case) for trial in entry["trials"]}))
    return None


def render_combined(bundles):
    pairs = []
    unpaired = []
    names = set()
    for path, runs, effect, context in bundles:
        if len(runs) != 2:
            continue
        by_module = {run["driver"]["module"]: run for run in runs}
        if by_module.keys() != set(bench.MODULES):
            unpaired.append(path.as_posix())
            continue
        stock, candidate = (by_module[module] for module in bench.MODULES)
        driver = candidate["driver"]
        model = driver["device_name"] or stock["driver"]["device_name"] or "Unknown GPU"
        arch = architecture(driver)
        if arch == "unknown":
            arch = architecture(stock["driver"])
        rows = bench.metric_comparison(stock, candidate, effect, context)
        pairs.append((arch, model, path, stock, candidate, rows))
        names.update(rows)
    pairs.sort(key=lambda pair: pair[:3])

    lines = ["# Combined driver benchmark results", ""]
    if unpaired:
        lines.extend(("Two-run bundles without one stock and one nvidia_rs capture:", ""))
        lines.extend(f'- <a href="{quote(path)}">{escape(path)}</a>' for path in sorted(unpaired))
        lines.append("")
    if not pairs:
        return "\n".join(lines + ["No paired stock and nvidia_rs results."]) + "\n"

    lines.extend(("Values are medians. Delta is nvidia_rs / stock. Bracketed numbers refer to the notes.", ""))
    notes = {}

    def unavailable(reasons, label="n/a"):
        markers = (f"[{notes.setdefault(reason, len(notes) + 1)}]" for reason in dict.fromkeys(reasons))
        return f"{label} <sup>" + "".join(markers) + "</sup>"

    cases = {name: case for group in bench.GROUPS.values() for case in group for name in bench.metric_names(case)}
    lines.extend(("<table>", "<thead>", '<tr><th rowspan="2">Metric</th>'))
    # Filled in after the rows so the version notes follow the per-cell notes.
    header = len(lines)
    lines.extend(("</tr>", "<tr>" + "<th>stock</th><th>nvidia_rs</th><th>delta</th>" * len(pairs) + "</tr>",
                  "</thead>"))
    for title, members in bench.group_metrics(names):
        lines.extend(("<tbody>", f'<tr><th colspan="{1 + 3 * len(pairs)}">{title}</th></tr>'))
        for name in members:
            cells = []
            for _, model, _, stock, candidate, rows in pairs:
                ratio, verdict = rows.get(name, (None, "unavailable"))
                reasons = []
                for run in (stock, candidate):
                    entry = run["metrics"].get(name)
                    reason = (None if verdict == "not comparable" and entry and entry["stats"]
                              else unavailable_reason(entry, run, cases.get(name)))
                    if not reason and verdict == "different workloads":
                        reason = verdict
                    if reason:
                        reasons.append(reason)
                        cells.append(unavailable([reason]))
                    else:
                        cells.append(bench.human_value(entry["stats"]["median"], entry["unit"]))
                if verdict == "different workloads":
                    reasons.append(verdict)
                elif verdict == "within noise":
                    verdict = "noise"
                if verdict in ("better", "worse", "noise"):
                    cells.append(f"{bench.ratio_text(ratio)} {verdict}")
                elif verdict == "not comparable":
                    cells.append(unavailable([bench.LLM_LOAD_CACHE_NOTE], verdict))
                else:
                    cells.append(unavailable(reasons or [verdict]))
                # Startup and tool timings can include GPU initialization when the
                # runs differ in persistence or initial state.
                if name in bench.COLD_METRICS and bench.startup_caveat(stock["driver"], candidate["driver"]):
                    note = (f"{model}: " + bench.startup_note(stock["driver"], candidate["driver"],
                                                              ("stock", "nvidia_rs")))
                    cells[-1] += f" <sup>[{notes.setdefault(note, len(notes) + 1)}]</sup>"
            lines.append(f"<tr><th>{escape(name)}</th>" + "".join(f"<td>{cell}</td>" for cell in cells) + "</tr>")
        if title == "LLM":
            lines.append(f'<tr><td colspan="{1 + 3 * len(pairs)}"><em>{escape(" ".join(DISCLAIMER))}</em></td></tr>')
        lines.append("</tbody>")
    lines.append("</table>")
    headings = []
    for arch, model, path, stock, candidate, _ in pairs:
        marker = ""
        if versions_differ(stock, candidate):
            note = f"{model}: " + VERSION_NOTE.replace("A and B", "stock and nvidia_rs")
            marker = f" <sup>[{notes.setdefault(note, len(notes) + 1)}]</sup>"
        headings.append(f'<th colspan="3"><a href="{quote(path.as_posix())}">{escape(model)} ({arch})</a>{marker}</th>')
    lines[header:header] = headings
    if notes:
        lines.extend(("", "## Notes", ""))
        lines.extend(f"{index}. {escape(bench.escape_md(reason))}" for reason, index in notes.items())
    return "\n".join(lines) + "\n"


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--results-dir", type=Path, default=ROOT, help="directory to index")
    parser.add_argument("--combined", action="store_true", help="also write COMBINED.md for paired results")
    args = parser.parse_args(argv)
    try:
        bundles = list(read_bundles(args.results_dir))
        summary = render(args.results_dir, bundles)
        if args.combined:
            combined = render_combined(bundles)
        bench.save_text(args.results_dir / "SUMMARY.md", summary)
        if args.combined:
            bench.save_text(args.results_dir / "COMBINED.md", combined)
    except (ValueError, OSError) as exc:
        parser.exit(1, f"benchmark_results_table: {exc}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
