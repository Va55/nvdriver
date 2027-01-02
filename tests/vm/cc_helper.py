"""Shared C compiler command resolution for offline tests under tests/vm."""
from __future__ import annotations

import os
import shlex
import shutil
import subprocess
from collections.abc import Mapping


def _resolve_relative_executable(argv: list[str]) -> list[str]:
    if argv and (os.sep in argv[0] or (os.altsep and os.altsep in argv[0])) and not os.path.isabs(argv[0]):
        return [os.path.join(os.getcwd(), argv[0]), *argv[1:]]
    return argv


def cc_cmd(env: Mapping[str, str] | None = None) -> list[str]:
    """Return argv prefix for the configured C compiler, preserving executable paths with spaces."""
    raw_cc = (os.environ if env is None else env).get("CC", "cc")
    if os.path.isfile(raw_cc) and os.access(raw_cc, os.X_OK):
        return _resolve_relative_executable([raw_cc])
    return _resolve_relative_executable(shlex.split(raw_cc) or ["cc"])


def available_cc_cmds(env: Mapping[str, str] | None = None) -> list[list[str]]:
    """Return installed gcc/clang argv prefixes, or [cc_cmd(env)] when neither is on PATH."""
    effective_env = os.environ if env is None else env
    path = effective_env.get("PATH") if env is None else effective_env.get("PATH", "")
    found = [[name] for name in ("gcc", "clang") if shutil.which(name, path=path)]
    return found or [cc_cmd(effective_env)]


def run_probe(
    probe: str | os.PathLike[str],
    case_name: str,
    *,
    cwd: str | os.PathLike[str] | None = None,
    input: bytes | str | None = None,
    timeout: float = 15,
    capture_output: bool = False,
    text: bool = False,
) -> subprocess.CompletedProcess:
    """Run a compiled-C probe binary with a bounded timeout and case-named failure."""
    try:
        return subprocess.run(
            [os.fspath(probe)],
            cwd=cwd,
            input=input,
            check=True,
            timeout=timeout,
            capture_output=capture_output,
            text=text,
        )
    except subprocess.TimeoutExpired as exc:
        raise AssertionError(f"{case_name} probe timed out after {timeout}s") from exc


def extract_block(source: str, start_marker: str, end_marker: str) -> str:
    """Extract an inclusive substring between start_marker and end_marker."""
    start = source.index(start_marker)
    end = source.index(end_marker, start) + len(end_marker)
    return source[start:end]


KMS_HW_DETACH_HEAD_CORE_STUB = (
    "static int kms_hw_detach_head_core(struct nv_rs_kms_device *d, u32 h, bool a) "
    "{ (void)d; (void)h; (void)a; return 0; }"
)
KMS_HW_QUIESCE_HEADS_FOR_ENABLE_STUB = (
    "static int kms_hw_quiesce_heads_for_enable(struct nv_rs_kms_device *d, u32 h, u32 dpy, bool a) "
    "{ (void)d; (void)h; (void)dpy; (void)a; return 0; }"
)
KMS_FAIL_NOOP_STUB = (
    "static inline int kms_fail_stub(int st, ...) { return st; }\n"
    "#define kms_fail(st, ...) kms_fail_stub((int)(st), __VA_ARGS__)"
)
KMS_DP_SLEEP_RESTORE_STUBS = (
    "static bool kms_dp_link_down_test(const struct nv_rs_kms_device *d, u32 dpy) "
    "{ (void)d; (void)dpy; return false; }\n"
    "static void kms_dp_mark_sleep_restore(struct nv_rs_kms_device *d, u32 dpy, bool r) "
    "{ (void)d; (void)dpy; (void)r; }\n"
    "static bool kms_dp_dpy_owned_by_other_head(const struct nv_rs_kms_device *d, "
    "const struct nv_rs_kms_head_state *hs, u32 dpy) "
    "{ (void)d; (void)hs; (void)dpy; return false; }"
)
KMS_HDMI_COMMIT_NOOP_STUBS = (
    "static int kms_hdmi_precheck_gsp(struct nv_rs_kms_device *d, u32 dpy, u64 hz) "
    "{ (void)d; (void)dpy; (void)hz; return 0; }\n"
    "static void kms_hdmi_unlock_aux(struct nv_rs_kms_device *d, u32 dpy) "
    "{ (void)d; (void)dpy; }\n"
    "static void kms_hdmi_rollback_disable_locked(struct nv_rs_kms_device *d, u32 dpy, const char *r, int rc) "
    "{ (void)d; (void)dpy; (void)r; (void)rc; }\n"
    "static bool kms_hdmi_drain_pending_disable(struct nv_rs_kms_device *d, u32 skip) "
    "{ (void)d; (void)skip; return true; }\n"
    "static int kms_enable_hdmi_gsp(struct nv_rs_kms_device *d, u32 dpy, bool on, u64 hz, bool *held) "
    "{ (void)d; (void)dpy; (void)on; (void)hz; if (held) *held = false; return 0; }\n"
    "static bool kms_train_hdmi_frl_gsp(struct nv_rs_kms_device *d, u32 dpy, u64 hz) "
    "{ (void)d; (void)dpy; (void)hz; return true; }"
)
