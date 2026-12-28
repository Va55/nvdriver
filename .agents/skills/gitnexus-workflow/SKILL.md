---
name: gitnexus-workflow
description: Use GitNexus code intelligence and fast-iteration build rules when exploring, modifying, or reviewing code in nvdriver.
---
# GitNexus & Fast-Iteration Workflow (`nvdriver`)

Follow this workflow in every session working on `nvdriver`:

## 1. Check Sandbox Capacity First

Before compiling or running heavy tests, inspect CPU and memory headroom:

```bash
nproc && free -h
```

Tune parallelism (`-j`, `CARGO_BUILD_JOBS`, `NV_RS_KBUILD_JOBS`, `NV_RS_VALIDATE_JOBS`) to fit the sandbox, and avoid fat LTO during intermediate dev iterations (use `cargo check` or thin/no LTO for dev builds) so the linker does not thrash.

## 2. Always Use GitNexus

Verify the index before exploring or editing:

```bash
gitnexus status
```

If no index exists yet (or it is stale after switching branches/commits), build or refresh it without modifying `AGENTS.md`/`GEMINI.md`/`CLAUDE.md`:

```bash
gitnexus analyze --skip-agents-md
```

Use GitNexus (MCP tools when available, or CLI) throughout the task:

- **Understand a symbol & callers/callees**: `gitnexus context <symbol>`
- **Blast radius before editing**: `gitnexus impact <symbol>`
- **Search execution flows**: `gitnexus query "<concept>"`
- **Trace call paths**: `gitnexus trace <from> <to>`
- **Verify diff impact before PR**: stage any new files (`git add` or `git add -N`), refresh the index with `gitnexus analyze --force --skip-agents-md`, then compare against the PR merge base: `gitnexus detect_changes --scope compare --base-ref "$(git merge-base origin/master HEAD)"` (or MCP `detect_changes(scope: "compare", base_ref: "<merge-base>")`)

## 3. Fast Iteration Loop (Defer LTO / `make modules` to the End)

Keep the existing Remote Agents conversation warm across small edits so the toolchain, `target/`, and `.gitnexus/` stay cached.

1. Iterate with fast checks:
   - `cargo check --workspace` (or targeted `cargo test -p nv-rs-core <filter>`)
   - Targeted `tests/offline` tests (`python3 tests/offline/<test_file>.py`)
   - `ruff check --select E9,F63,F7,F82 ...`
   - `SHELLCHECK_OPTS="-e SC2012" actionlint`
2. Run fat LTO / `make modules` (and full `make check` / codegen gates) **once at the very end** before opening a PR (exception: per `AGENTS.md` §1.5/§2, always run `tools/validate_all.sh` — which includes `make modules` — before every hardware run).
