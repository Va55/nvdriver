# GEMINI.md

Remote-agent and development-loop rules for Antigravity working in `nvdriver`. All core REA parity, machine-safety, PR review, and code-deduplication rules in [AGENTS.md](AGENTS.md) remain in full effect.

## Remote Agent & Build Iteration Rules

1. **Iterate with fast checks; defer LTO and `make modules` to the end.**
   - During development, iterate using fast checks: `ruff`, `actionlint`, targeted `tests/offline` (or specific unit test filters), and `cargo check` / targeted `cargo test -p <crate> <filter>`.
   - Run full LTO and `make modules` (and heavy full-suite gates) **only once at the very end** before opening or updating a PR (exception: per `AGENTS.md` §1.5/§2, always run `tools/validate_all.sh` — which includes `make modules` — before every hardware run).
   - GitNexus requires Node.js 20 or newer; install a supported Node version before setup if the distro npm package supplies an older one.
   - From the repository root, activate the setup’s isolated Python environment and user-local tools in each new shell with `export PATH="$PWD/target/agent-venv/bin:$HOME/.local/bin:$HOME/.cargo/bin:$PATH"`; this supplies the pinned `python3`, `ruff` and `actionlint`, plus `gitnexus`. Re-run setup to restore dependencies after a Python upgrade or interrupted install.
   - If `/lib/modules/$(uname -r)/build` is absent, pass `KERNEL_OUTPUT=/usr/src/linux-headers-<ver> KERNEL_UNAME=<ver>` on `make modules` or `tools/validate_all.sh --offline`, without exporting them globally. The full live gate requires matching running-kernel headers and remains mandatory before hardware work.

2. **Reuse the active Remote Agents conversation across small changes.**
   - Do not spin up a new Remote Agents conversation per small change; keep working in the existing session so the installed toolchain, `target/` build cache, and `.gitnexus/` index stay warm.

3. **Check sandbox capacity and tune parallelism / LTO for dev builds.**
   - Before heavy builds or links, check sandbox capacity with `nproc && free -h`.
   - Tune build parallelism (`-j`, `CARGO_BUILD_JOBS`, `NV_RS_KBUILD_JOBS`, `NV_RS_VALIDATE_JOBS`) to fit available CPUs and RAM, and prefer thin or no LTO for intermediate dev builds so the linker does not thrash or OOM.

4. **Always use `gitnexus`.**
   - Use `gitnexus` (via MCP tools if connected, or the `gitnexus` CLI) for codebase exploration, symbol lookup, call-chain tracing, blast-radius analysis (`impact`), and diff verification before making edits and before opening a PR.
   - To enable the optional MCP integration, run `gemini mcp add --scope user gitnexus "$(command -v gitnexus)" mcp` after setup.
   - Check index freshness with `gitnexus status`. If `.gitnexus/` is absent or stale in a fresh sandbox, build/refresh it with `gitnexus analyze --skip-agents-md` (which preserves `AGENTS.md`/`CLAUDE.md` and respects `.gitnexusignore`) and reuse the warm index across iterations. Before running the final `detect_changes`, stage any new files (`git add` or `git add -N`), refresh the index with `gitnexus analyze --force --skip-agents-md`, and compare against the PR merge base (`gitnexus detect_changes --scope compare --base-ref "$(git merge-base origin/master HEAD)"`).
