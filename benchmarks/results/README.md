# Contribute driver benchmark results

1. Run the [driver benchmark](../../docs/DRIVER_BENCHMARK.md) on your GPU.
   Add `--llm` to include llama.cpp measurements. Allow roughly 2 GB of
   downloads on the first run and several minutes of extra runtime. Compiling
   llama.cpp from source needs a separate `--allow-source-build`.
   If you have a stock capture, run both drivers with matching settings and
   startup state. A single nvdriver capture is welcome.
2. Create the local sharing files.

   ```sh
   python3 tools/driver_bench.py report stock.json nvdriver.json --out-dir share
   # Or, for a single driver
   python3 tools/driver_bench.py report nvdriver.json --out-dir share
   ```

3. Review `report.md` and `result.json` before sharing. The report tool removes
   identifying metadata such as GPU UUIDs, serials, PCI addresses, host and
   user names, local paths, MAC/IP addresses and raw diagnostics. It keeps
   the GPU model, PCI vendor/device ID, software versions, settings and
   measurements. The tool never uploads results.

   For incomplete runs, each capture in `result.json` keeps its `passed` and
   `interrupted` flags, a scrubbed `stop` reason (or `null`), and structured
   `worker_errors`. Recorded metrics can be partial or skipped; a skipped
   metric has no statistics. A metric that was never recorded may be absent.
   The `tests` object contains only recognized test summaries with a supported
   status and numeric duration. The `llm` object may be empty when no backend
   metadata was recorded. Missing entries do not indicate a successful run.

4. Open a [Real-Silicon GPU Bring-up Report issue](../../.github/ISSUE_TEMPLATE/gpu_bringup_report.yml)
   and use its requested **Benchmark** field to paste `report.md` and attach
   `result.json`. If the issue form rejects a JSON attachment, use a ZIP.
   For a [field report PR](../../docs/FIELD_REPORTS.md), add `result.json` at
   `benchmarks/results/<arch>/<gpu-slug>-<YYYYMMDD>-<digest>.json`, using the path
   printed by the report command. The digest comes from the scrubbed result, so
   a different capture on the same day gets a different name. The index scans
   `.json` files recursively under `benchmarks/results/` and expects each to
   be a scrubbed result bundle containing one or two captures. Keep raw
   captures and unrelated JSON outside that tree.

   Regenerate the [results summary](SUMMARY.md) locally from the repository
   root and include it in the PR; the repository's CI workflows do not
   generate the index.

   ```sh
   python3 tools/benchmark_results_table.py
   ```

   Add `--combined` to also write `COMBINED.md` with median measurements,
   stock-to-nvdriver comparisons, and notes for unavailable values.
