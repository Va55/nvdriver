#!/bin/bash
set -euo pipefail

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
accept=${P4_ACCEPT_DIR:-"$repo/target/p4-acceptance"}; legacy=${P4_LEGACY_DIR:-"$repo/target/p4-validation"}; guest=${P4_GUEST_DIR:-"$accept/guest"}
hold_dir=/var/tmp/nvdriver-p4-holds; tee_bin=tee; HOLD_DIR_ID=""
valid_bdf() { [[ ${1:-} =~ ^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$ ]]; }
valid_exit_rc() { [[ ${1:-} =~ ^(25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])$ ]]; }
hold_op() {
    PYTHONDONTWRITEBYTECODE=1 python3 - "$hold_dir" "${HOLD_DIR_ID:-}" "$@" <<'PY'
import os, stat, sys
hdir, expect, op, bdf = sys.argv[1:5]; fields = sys.argv[5:]
if not os.path.isabs(hdir) or os.path.normpath(hdir) != hdir or hdir == "/": raise SystemExit(f"ABORT: untrusted hold directory path: {hdir}")
parts, euid, dfd, fname, O_DIR = [p for p in hdir.split("/") if p], os.geteuid(), os.open("/", os.O_RDONLY | os.O_DIRECTORY), f"{bdf}.hold", os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
body = "".join(f"{k}={v}\n" for k, v in zip(("status", "bdf", "mode", "reason", "qemu_exit", "serial_exit", "log"), ("incomplete", bdf, *fields))) if fields else ""
def assert_reg():
    if not stat.S_ISREG(os.lstat(fname, dir_fd=dfd).st_mode): raise SystemExit(f"ABORT: non-regular hold file: {hdir}/{fname}")
try:
    for part in parts[:-1]:
        nd = os.open(part, O_DIR, dir_fd=dfd); os.close(dfd); dfd = nd; st = os.fstat(dfd); m = stat.S_IMODE(st.st_mode)
        if st.st_uid not in (0, euid) or ((m & 0o022) and not (m & stat.S_ISVTX)): raise SystemExit(f"ABORT: untrusted hold ancestor: {part}")
    try: nd = os.open(parts[-1], O_DIR, dir_fd=dfd)
    except FileNotFoundError:
        if op in ("check", "release"): raise SystemExit(f"ABORT: hold directory vanished: {hdir}" if expect else 0)
        try: os.mkdir(parts[-1], 0o700, dir_fd=dfd)
        except FileExistsError: pass
        nd = os.open(parts[-1], O_DIR, dir_fd=dfd)
    os.close(dfd); dfd = nd; st = os.fstat(dfd); m = stat.S_IMODE(st.st_mode); did = f"{st.st_dev}:{st.st_ino}"
    if st.st_uid != euid or (m & 0o077): raise SystemExit(f"ABORT: untrusted hold directory permissions/owner: {hdir}")
    if expect and did != expect: raise SystemExit(f"ABORT: hold directory changed mid-run: {hdir}")
    if op == "check":
        try: stf = os.lstat(fname, dir_fd=dfd)
        except FileNotFoundError: raise SystemExit(0)
        sys.stderr.write(f"ABORT: GPU {bdf} is on hold for recovery ({hdir}/{fname}):\n")
        if stat.S_ISREG(stf.st_mode):
            with os.fdopen(os.open(fname, os.O_RDONLY | os.O_NOFOLLOW, dir_fd=dfd), "r", encoding="utf-8", errors="replace") as f: sys.stderr.write(f.read())
        raise SystemExit(1)
    if op == "acquire":
        try: fd = os.open(fname, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600, dir_fd=dfd)
        except FileExistsError: raise SystemExit(f"ABORT: GPU {bdf} is already on hold for recovery ({hdir}/{fname})")
        with os.fdopen(fd, "w", encoding="utf-8") as f: f.write(body)
        print(did)
    elif op == "write":
        try: assert_reg()
        except FileNotFoundError: pass
        tmp = f".{bdf}.hold.{os.getpid()}"
        try:
            with os.fdopen(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600, dir_fd=dfd), "w", encoding="utf-8") as f: f.write(body); f.flush(); os.fsync(f.fileno())
            os.replace(tmp, fname, src_dir_fd=dfd, dst_dir_fd=dfd)
        except BaseException:
            try: os.unlink(tmp, dir_fd=dfd)
            except OSError: pass
            raise
    elif op == "release":
        try: assert_reg(); os.unlink(fname, dir_fd=dfd)
        except FileNotFoundError: pass
finally: os.close(dfd)
PY
}
require_gpu_not_held() { valid_bdf "$1" || return 1; hold_op check "$1"; }
write_gpu_hold() { valid_bdf "$2" || return 1; hold_op write "$2" "$3" "$4" "$5" "$6" "$7"; }
acquire_gpu_hold() { valid_bdf "$1" || return 1; require_gpu_not_held "$1"; HOLD_DIR_ID=$(hold_op acquire "$1" "$2" run_in_progress pending pending "$3"); }
release_gpu_hold() { [ -n "$1" ] || return 0; valid_bdf "$1" || return 1; hold_op release "$1" && HOLD_DIR_ID=""; }
validate_timeout_s() { [[ $1 =~ ^([0-9]+(\.[0-9]+)?|\.[0-9]+)$ ]] && awk -v v="$1" 'BEGIN { exit !(v + 0 > 0 && v + 0 <= 86400) }' || { printf 'Invalid %s (expected positive finite <= 86400): %s\n' "${2:-P4_QEMU_TIMEOUT_S}" "$1" >&2; return 1; }; }

check_serial_evidence() {
    local mode=$1 log=$2 guest_mode pass_pattern
    case "$mode" in cuda-preflight-stock|cuda-preflight-rust) guest_mode=${mode#cuda-}; pass_pattern='^P4_PREFLIGHT_PASS$' ;; cuda-stock|cuda-rust) guest_mode=${mode#cuda-}; pass_pattern='^P4_CUDA_PASS$' ;; *) printf 'invalid_mode'; return 1 ;; esac
    awk -v mode_pat="^P4_MODE=${guest_mode}([[:space:]]|$)" -v pass_pat="$pass_pattern" '
        { sub(/\r$/, "") }
        $0 ~ mode_pat { mode_n++; mode_l = NR; next } /^P4_MODE=/ { mode_bad++ }
        $0 ~ pass_pat { pass_n++; if (!pass_l) pass_l = NR }
        /^P4_TEARDOWN_EXIT=0$/ { td_n++; td_l = NR; next } /^P4_TEARDOWN_EXIT=/ { td_bad++ }
        /^P4_GUEST_EXIT=0$/ { ge_n++; ge_l = NR; next } /^P4_GUEST_EXIT=/ { ge_bad++ }
        /^(\[[[:space:]]*[0-9]+\.[0-9]+\][[:space:]]+)?reboot: Power down$/ { pd_n++; pd_l = NR }
        /^(\[[[:space:]]*[0-9]+\.[0-9]+\][[:space:]]+)?sysrq: Resetting$/ { reset_n++ }
        END {
            if (mode_bad > 0 || mode_n != 1) { print "mismatched_mode_marker"; exit 1 }
            if (td_bad > 0 || td_n != 1) { print "missing_teardown_receipt"; exit 1 }; if (ge_bad > 0 || ge_n != 1) { print "missing_guest_receipt"; exit 1 }
            if (pd_n != 1) { print "missing_guest_shutdown"; exit 1 }; if (reset_n > 0) { print "unexpected_guest_reset"; exit 1 }
            if (pass_n != 1) { print "missing_pass_marker"; exit 1 }; if (!(mode_l < pass_l && pass_l < td_l && td_l < ge_l && ge_l < pd_l)) { print "out_of_order_shutdown_evidence"; exit 1 }
        }' "$log"
}
run_bounded_pipeline() {
    local timeout_s=$1 log=$2 kill_after=${P4_QEMU_KILL_AFTER_S:-5} status_file wrap_rc=0 sig_rc=0 pid="" extra="" rest=""; shift 2
    validate_timeout_s "$timeout_s" P4_QEMU_TIMEOUT_S; validate_timeout_s "$kill_after" P4_QEMU_KILL_AFTER_S; status_file=$(mktemp); set +e
    trap 'sig_rc=143; [ -z "$pid" ] || kill -TERM "$pid" 2>/dev/null || true' TERM; trap 'sig_rc=130; [ -z "$pid" ] || kill -TERM "$pid" 2>/dev/null || true' INT
    timeout -k "$kill_after" "$timeout_s" bash -c 'log=$1 status_file=$2 tee_cmd=$3; shift 3; trap ":" TERM; set +e; "$@" 2>&1 | "$tee_cmd" -a "$log"; printf "%s %s\n" "${PIPESTATUS[0]}" "${PIPESTATUS[1]}" > "$status_file"' _ "$log" "$status_file" "$tee_bin" "$@" &
    pid=$!; [ "$sig_rc" -eq 0 ] || kill -TERM "$pid" 2>/dev/null || true
    while true; do wait "$pid" && { wrap_rc=0; break; } || wrap_rc=$?; kill -0 "$pid" 2>/dev/null || break; done
    trap - TERM INT; [ "$sig_rc" -eq 0 ] || wrap_rc=$sig_rc; set -e; PIPE_QEMU_RC="" PIPE_TEE_RC=""
    if [ "$wrap_rc" -eq 124 ] || [ "$wrap_rc" -eq 137 ] || [ "$wrap_rc" -eq 143 ] || [ "$wrap_rc" -eq 130 ]; then PIPE_QEMU_RC=$wrap_rc PIPE_TEE_RC=$wrap_rc
    elif [ "$wrap_rc" -ne 0 ] || ! { read -r PIPE_QEMU_RC PIPE_TEE_RC extra && { ! read -r rest && [ -z "$rest" ]; }; } < "$status_file" 2>/dev/null ||
        [ -n "$extra" ] || ! valid_exit_rc "$PIPE_QEMU_RC" || ! valid_exit_rc "$PIPE_TEE_RC"; then
        PIPE_QEMU_RC=${wrap_rc:-1}; [ "$PIPE_QEMU_RC" -ne 0 ] || PIPE_QEMU_RC=1; PIPE_TEE_RC=1
    fi
    rm -f -- "$status_file"
}
check_host_nvidia_threads() {
    local ps_out grep_rc=0; ps_out=$(ps -eLo stat,comm) || { echo 'ABORT: host thread inspection failed' >&2; return 1; }
    grep -E '^D[^[:space:]]*[[:space:]]+.*(nv_open_q|nvidia)' <<<"$ps_out" >/dev/null || grep_rc=$?
    [ "$grep_rc" -eq 1 ] || { echo 'ABORT: blocked NVIDIA kernel thread or filter error' >&2; return 1; }
}
read_host_tainted() { cat /proc/sys/kernel/tainted 2>/dev/null; }
check_host_health() { local taint; taint=$(read_host_tainted) || return 1; [[ $taint =~ ^[0-9]+$ ]] && [ "$((taint & 128))" -eq 0 ] && check_host_nvidia_threads; }
manifest_query() {
    PYTHONDONTWRITEBYTECODE=1 python3 - "$@" <<'PY'
import os, re, sys
base, manifest, op, reqs, seen = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4:], {}
def norm(p): return os.path.realpath(p if os.path.isabs(p) else os.path.join(base, p))
with open(manifest, "r", encoding="utf-8", errors="surrogateescape", newline="\n") as fh:
    for raw in fh:
        line = raw[:-1] if raw.endswith("\n") else raw; esc = line.startswith("\\"); line = line[1:] if esc else line
        if not re.match(r"^[0-9a-fA-F]{64}  ", line): raise SystemExit(f"Malformed checksum record in {manifest}")
        p = re.sub(r"\\([\\n])", lambda m: "\n" if m.group(1) == "n" else "\\", line[66:]) if esc else line[66:]
        seen.setdefault(norm(p), []).append(line[:64].lower())
if op == "check":
    missing = [r for r in reqs if norm(r) not in seen]
    if missing: raise SystemExit(f"Launch inputs not covered by {manifest}: {missing}")
else:
    ds = seen.get(norm(reqs[0]), [])
    if len(ds) != 1: raise SystemExit(f"Expected one SHA-256 for {reqs[0]} in {manifest}")
    sys.stdout.write(ds[0])
PY
}
manifest_digest() { manifest_query "$repo" "$1" digest "$2"; }; verify_launch_inputs() { local b=$1 m=$2; shift 2; manifest_query "$b" "$m" check "$@"; }
verify_matched_guest_run() {
    local mode=$1 log=$2 qemu_rc=$3 tee_rc=$4 bdf=${5:-} reason="" hold_file=""
    printf 'P4_QEMU_EXIT=%s\n' "$qemu_rc" >> "$log" || return 1
    if ! valid_exit_rc "$qemu_rc" || [ "$qemu_rc" -ne 0 ]; then if [[ $qemu_rc =~ ^(124|137)$ ]]; then reason=qemu_timeout; elif [[ $qemu_rc =~ ^(130|143)$ ]]; then reason=launcher_terminated; else reason=qemu_nonzero_exit; fi
    elif ! valid_exit_rc "$tee_rc" || [ "$tee_rc" -ne 0 ]; then reason=serial_recorder_failed
    elif ! reason=$(check_serial_evidence "$mode" "$log"); then reason=${reason:-serial_validation_failed}
    elif [ -n "$bdf" ] && ! check_host_health >/dev/null 2>&1; then reason=host_unhealthy; fi
    if [ -n "$reason" ]; then
        if [ -n "$bdf" ]; then hold_file="$hold_dir/$bdf.hold"; write_gpu_hold "$hold_file" "$bdf" "$mode" "$reason" "$qemu_rc" "$tee_rc" "$log"; printf 'Incomplete run (%s); GPU %s left on hold at %s (QEMU=%s serial=%s, log=%s)\n' "$reason" "$bdf" "$hold_file" "$qemu_rc" "$tee_rc" "$log" >&2
        else printf 'Incomplete run (%s); QEMU=%s serial=%s, see %s\n' "$reason" "$qemu_rc" "$tee_rc" "$log" >&2; fi
        grep -E '^P4_(MODE|STEP|TEARDOWN_EXIT|GUEST_EXIT|QEMU_EXIT)|reboot: Power down' "$log" | tail -12 >&2 || true; return 1
    fi
    release_gpu_hold "$bdf"
}
run_matched_guest_main() {
    local mode=${1:?expected cuda-stock, cuda-rust, cuda-preflight-stock or cuda-preflight-rust} guest_mode accel cpu bdf="" p rust_digest helper_digest devinit_digest rust_args="" param_types trace log timeout_s=${P4_QEMU_TIMEOUT_S:-330} old_pwd=$PWD rc=0; local -a vfio=()
    case "$mode" in cuda-stock|cuda-rust|cuda-preflight-stock|cuda-preflight-rust) guest_mode=${mode#cuda-} ;; *) exit 2 ;; esac
    validate_timeout_s "$timeout_s" P4_QEMU_TIMEOUT_S; validate_timeout_s "${P4_QEMU_KILL_AFTER_S:-5}" P4_QEMU_KILL_AFTER_S
    cd "$repo"; exec 9< "$guest"; flock -s 9
    grep -q '  tests/p4/matched_guest_init.sh$' "$guest/inputs.sha256" || { echo "Build the selected guest directory with tests/p4/build_matched_guest.sh" >&2; exit 1; }
    rust_digest=$(manifest_digest "$accept/guest/rust-module.sha256" "$accept/guest/modules/nvidia_rs.ko"); helper_digest=$(manifest_digest "$accept/guest/rust-module.sha256" "$accept/guest/modules/nvidia_rs_dma_retention.ko"); devinit_digest=$(manifest_digest "$guest/inputs.sha256" "$legacy/guest-share/firmware/gp10x.fw")
    case "$guest_mode" in
        preflight-stock|preflight-rust) test "$#" -eq 1; if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then accel=kvm cpu=host; else accel=tcg cpu=max; fi ;;
        stock|rust)
            test "$#" -eq 2; bdf=$2; valid_bdf "$bdf"; require_gpu_not_held "$bdf"; p=/sys/bus/pci/devices/$bdf
            test "$(cat "$p/vendor")" = 0x10de; test "$(cat "$p/device")" = 0x1bb3; test "$(basename "$(readlink "$p/driver")")" = vfio-pci; test -c /dev/kvm
            PYTHONDONTWRITEBYTECODE=1 python3 - "$repo/tools/vm" "$bdf" <<'PYTHON'
from pathlib import Path; import sys; sys.path.insert(0, sys.argv[1]); from run_vfio_guest import bindable_members, validate_iommu_group
bdf = sys.argv[2]; members = [e.name for e in (Path("/sys/bus/pci/devices") / bdf / "iommu_group/devices").iterdir()]; transfer = bindable_members(bdf, validate_iommu_group(bdf, members))
if transfer != [bdf]: raise SystemExit(f"Expected one GPU endpoint for this run, would transfer {transfer}")
print(f"IOMMU members {sorted(members)}; transferring {transfer}")
PYTHON
            check_host_health; ulimit -l 8388608; accel=kvm cpu=host; vfio=(-device pcie-root-port,id=rp1,slot=1,chassis=1 -device "vfio-pci,host=$bdf,bus=rp1") ;;
        *) exit 2 ;;
    esac
    case "$guest_mode" in preflight-rust|rust) param_types=$(modinfo -F parmtype "$accept/guest/modules/nvidia_rs.ko"); trace=0; grep -Fxq 'open_trace:bool' <<<"$param_types" && trace=1 || true; rust_args=" loglevel=8 p4_open_trace=$trace p4_rust_sha256=$rust_digest p4_rust_helper_sha256=$helper_digest p4_devinit_sha256=$devinit_digest" ;; esac
    local qemu_bin=${P4_QEMU_BIN:-"$legacy/qemu-root/usr/bin/qemu-system-x86_64"} bios_bin="$legacy/qemu-root/usr/share/seabios/bios-256k.bin" kernel_img="$legacy/guest-sys/boot/vmlinuz-5.15.0-204-generic" initrd_img="$guest/initramfs.cpio.gz"
    if [[ $qemu_bin != */* ]]; then qemu_bin=$(type -P -- "$qemu_bin") || { printf 'QEMU binary not found in PATH: %s\n' "$qemu_bin" >&2; exit 1; }; fi
    mkdir -p "$guest/log"; log=$(mktemp "$guest/log/$mode.XXXXXX.log"); printf 'Serial log %s\n' "$log"; printf 'P4_INPUTS_SHA256=%s\n' "$(sha256sum < "$guest/inputs.sha256" | cut -d ' ' -f1)" >> "$log"
    sha256sum --strict -c "$guest/inputs.sha256" "$accept/guest/rust-module.sha256" | tee -a "$log"; verify_launch_inputs "$repo" "$guest/inputs.sha256" "$qemu_bin" "$bios_bin" "$kernel_img" "$initrd_img"
    [ -z "$bdf" ] || acquire_gpu_hold "$bdf" "$mode" "$log"
    run_bounded_pipeline "$timeout_s" "$log" "$qemu_bin" -machine "q35,accel=$accel" -cpu "$cpu" -m 3072 -smp 3 -nodefaults -display none -serial stdio -monitor none -no-reboot -nic none -bios "$bios_bin" -kernel "$kernel_img" -initrd "$initrd_img" -append "console=ttyS0 rdinit=/init panic=-1 nokaslr pci=realloc p4_mode=$guest_mode$rust_args" -virtfs "local,path=$legacy/guest-share,mount_tag=lab,security_model=none,readonly=on" -virtfs "local,path=$accept,mount_tag=accept,security_model=none,readonly=on" "${vfio[@]}" 9<&-
    verify_matched_guest_run "$mode" "$log" "$PIPE_QEMU_RC" "$PIPE_TEE_RC" "$bdf" || rc=$?; exec 9<&-; cd "$old_pwd"; return "$rc"
}
if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then run_matched_guest_main "$@"; fi
