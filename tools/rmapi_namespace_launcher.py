#!/usr/bin/env python3
"""Run a command in a private mount namespace that presents the Rust driver's
device nodes under the names the unmodified NVIDIA userspace libraries expect.

The original nvidia driver stays loaded and keeps its own nodes. Inside the
namespace the command sees:

  /dev                       a read-only, nodev tmpfs holding only generic nodes
                             (null, zero, ...), /dev/nvidiactl and /dev/nvidia<N>
                             bind-mounted from the Rust nodes, and the
                             /dev/char/195:<minor> symlinks; /dev/nvidia-uvm and
                             /dev/nvidia-modeset are bind-mounted from the Rust
                             UVM and modeset nodes (--uvm-node / --modeset-node)
                             when those nodes exist
  /proc/driver/nvidia        a staged directory: params (ModifyDeviceFiles: 0)
                             and gpus/<bdf>/
  /sys/module/<m>/initstate  left alone when the host has it, otherwise staged

The bind mounts are a snapshot taken when the namespace starts: if the Rust
modeset or UVM module is reloaded while the command runs, the node inside the
namespace is stale — restart the launcher after a module reload.

Why this shape (libcuda.so.580.178.04, addresses are file virtual addresses):

  * With ModifyDeviceFiles != 1 the node helper 0x4457a0 only calls 0x4394b0,
    which accepts any character device under /dev/ whose /dev/char/<maj>:<min>
    symlink exists or can be created (fallback: equal st_ino). No st_rdev
    comparison, no mknod. The caller (0x4961b0..0x4961bf) then skips 0x488850,
    the only place that insists on major 195.
  * The UVM path (0x31cf1a..0x31cf27) calls the same helper WITHOUT a params
    file, so ModifyDeviceFiles defaults to 1 there: a missing /dev/nvidia-uvm is
    created with mknod(<major of nvidia-uvm in /proc/devices>, 0), which would
    be a node of the ORIGINAL driver. /dev is therefore read-only (mknod and
    remove fail) and nodev (a node created anyway cannot be opened), and the
    host /dev is not reachable by path inside the namespace.

Dry run (no mount, no open of a device node, no privileged call):

    rmapi_namespace_launcher.py --dry-run [--json] --gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 \\
        --bdf 0=0000:b3:00.0 -- /bin/true

Real mode needs root. It never creates, removes or chmods anything under the
host's /dev, /proc or /sys: every file is staged below --workdir, and every
mount happens after the process has verified that it left the parent's mount
namespace. When --workdir is omitted, the launcher mounts a namespace-private
tmpfs over the auto-created temporary directory, detaches it and removes the
empty directory before exec so the host keeps no rmapi-ns-* tree and the kernel
reclaims the tmpfs on namespace exit. An explicit --workdir stays caller-managed.
"""

import argparse
import ctypes
import dataclasses
import json
import os
import re
import shutil
import stat
import sys
import tempfile
from typing import Dict, List, Optional, Sequence, Tuple

NVIDIA_MAJOR = 195  # hard-coded in libcuda: mov $0xc3,%edi at 0x4961a4
CTL_MINOR = 255
DEFAULT_CTL_NODE = "/dev/nvidia-rs-rmapi-ctl"
DEFAULT_UVM_NODE = "/dev/nvidia-rs-uvm"
DEFAULT_MODESET_NODE = "/dev/nvidia-rs-modeset"
# "<major>:<minor>" of the Rust UVM node when it stands in for nvidia-uvm (absent while it is a misc device).
RUST_UVM_RDEV_PATH = "/sys/class/nvidia-rs-compat/nvidia-rs-uvm/dev"
MODPROBE = "/usr/bin/nvidia-modprobe"
PARAMS_PATH = "/proc/driver/nvidia/params"
MODULES = ("nvidia", "nvidia_uvm")
# The four keys libcuda's parser (0x4455e0) reads; used only when the host has
# no params file to copy the full key list from.
FALLBACK_PARAMS = "ModifyDeviceFiles: 1\nDeviceFileUID: 0\nDeviceFileGID: 0\nDeviceFileMode: 438\n"
# Character-device names of the original driver stack in /proc/devices.
ORIGINAL_CHRDEV_NAMES = frozenset({
    "nvidia", "nvidiactl", "nvidia-modeset", "nvidia-uvm", "nvidia-nvlink",
    "nvidia-caps", "nvidia-caps-imex-channels", "nvidia-nvswitch",
})
# Generic nodes a normal process expects; bind-mounted from the host /dev.
GENERIC_NODES = ("null", "zero", "full", "random", "urandom", "tty")
DEV_SYMLINKS = (("fd", "/proc/self/fd"), ("stdin", "/proc/self/fd/0"),
                ("stdout", "/proc/self/fd/1"), ("stderr", "/proc/self/fd/2"),
                ("ptmx", "pts/ptmx"))
STRACE_FILTER = ("trace=stat,newfstatat,mknod,mknodat,symlink,symlinkat,unlink,unlinkat,"
                 "execve,openat,access,faccessat,ioctl")
REPORTED_ENV = ("LD_PRELOAD", "LD_LIBRARY_PATH", "CUDA_VISIBLE_DEVICES")
HOST_PSEUDO_ROOTS = ("/dev", "/proc", "/sys")
# The only mount targets outside the staging directory.
FINAL_MOUNT_TARGETS = frozenset({"/dev", "/proc/driver", "/proc/driver/nvidia", "/sys/module",
                                 MODPROBE})

MOUNT_FLAGS = {"rdonly": 1, "nosuid": 2, "nodev": 4, "noexec": 8, "remount": 32,
               "bind": 4096, "move": 8192, "rec": 16384, "private": 1 << 18}
MNT_DETACH = 2
CLONE_NEWNS = 0x00020000

PLANNED = "planned"
SOURCE_MISSING = "source missing"
SKIPPED = "skipped"

BDF_RE = re.compile(r"^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$")


class LauncherError(Exception):
    """A condition under which the launcher refuses to continue."""


@dataclasses.dataclass(frozen=True)
class NodeInfo:
    """Result of stat() on a path; the node is never opened."""
    exists: bool
    is_chr: bool = False
    major: int = 0
    minor: int = 0
    mode: int = 0
    uid: int = 0
    gid: int = 0

    def describe(self) -> str:
        if not self.exists:
            return "missing"
        if not self.is_chr:
            return "not a character device"
        return "char %d:%d mode %04o owner %d:%d" % (self.major, self.minor, self.mode,
                                                      self.uid, self.gid)


@dataclasses.dataclass(frozen=True)
class Config:
    ctl_node: str
    gpu_nodes: Dict[int, str]
    uvm_node: str
    modeset_node: str
    bdfs: Dict[int, str]
    workdir: str
    user: Optional[Tuple[int, int]]
    strace_out: Optional[str]
    command: List[str]
    auto_workdir: bool = False


@dataclasses.dataclass(frozen=True)
class HostFacts:
    """Everything the plan depends on, gathered with stat() and text reads only."""
    nodes: Dict[str, NodeInfo]
    params_text: Optional[str]
    proc_driver_nvidia_exists: bool
    proc_driver_entries: List[str]
    module_initstate: Dict[str, Optional[str]]
    sys_module_entries: List[str]
    chrdev_majors: Dict[str, int]
    rust_uvm_rdev: Optional[str]
    modprobe_exists: bool
    strace_path: Optional[str]
    env: Dict[str, str]


@dataclasses.dataclass
class Step:
    kind: str
    summary: str
    status: str = PLANNED
    detail: Dict[str, object] = dataclasses.field(default_factory=dict)


@dataclasses.dataclass
class Plan:
    workdir: str
    steps: List[Step]
    problems: List[str]
    warnings: List[str]

    def to_json(self) -> Dict[str, object]:
        return {"workdir": self.workdir, "problems": self.problems, "warnings": self.warnings,
                "steps": [dataclasses.asdict(step) for step in self.steps]}


# ---------------------------------------------------------------------------
# Host inspection (stat and text reads only)
# ---------------------------------------------------------------------------

def stat_node(path: str) -> NodeInfo:
    try:
        st = os.stat(path)
    except OSError:
        return NodeInfo(exists=False)
    return NodeInfo(exists=True, is_chr=stat.S_ISCHR(st.st_mode), major=os.major(st.st_rdev),
                    minor=os.minor(st.st_rdev), mode=stat.S_IMODE(st.st_mode),
                    uid=st.st_uid, gid=st.st_gid)


def read_text(path: str) -> Optional[str]:
    try:
        with open(path, "r", encoding="ascii", errors="replace") as handle:
            return handle.read()
    except OSError:
        return None


def list_dir(path: str) -> List[str]:
    try:
        return sorted(os.listdir(path))
    except OSError:
        return []


def parse_chrdev_majors(proc_devices: str) -> Dict[str, int]:
    """Return {name: major} for the 'Character devices:' section of /proc/devices."""
    majors: Dict[str, int] = {}
    in_chr = False
    for line in proc_devices.splitlines():
        if line.startswith("Character devices:"):
            in_chr = True
        elif line.startswith("Block devices:"):
            in_chr = False
        elif in_chr and line.strip():
            number, _, name = line.strip().partition(" ")
            if number.isdigit() and name:
                majors[name.strip()] = int(number)
    return majors


def gather_host_facts(config: Config) -> HostFacts:
    paths = [config.ctl_node, config.uvm_node, config.modeset_node, *config.gpu_nodes.values()]
    paths += ["/dev/" + name for name in GENERIC_NODES]
    initstate = {}
    for module in MODULES:
        text = read_text("/sys/module/%s/initstate" % module)
        initstate[module] = text.strip() if text is not None else None
    return HostFacts(
        nodes={path: stat_node(path) for path in paths},
        params_text=read_text(PARAMS_PATH),
        proc_driver_nvidia_exists=os.path.isdir("/proc/driver/nvidia"),
        proc_driver_entries=list_dir("/proc/driver"),
        module_initstate=initstate,
        sys_module_entries=list_dir("/sys/module"),
        chrdev_majors=parse_chrdev_majors(read_text("/proc/devices") or ""),
        rust_uvm_rdev=read_text(RUST_UVM_RDEV_PATH),
        modprobe_exists=os.path.lexists(MODPROBE),
        strace_path=shutil.which("strace"),
        env={name: os.environ[name] for name in REPORTED_ENV if name in os.environ},
    )


# ---------------------------------------------------------------------------
# Plan construction (pure: depends only on Config and HostFacts)
# ---------------------------------------------------------------------------

def render_params(host_text: Optional[str]) -> str:
    """Copy the host's key list and values, with ModifyDeviceFiles forced to 0."""
    lines = (host_text if host_text is not None else FALLBACK_PARAMS).splitlines()
    out, seen = [], False
    for line in lines:
        if line.split(":", 1)[0] == "ModifyDeviceFiles":
            line, seen = "ModifyDeviceFiles: 0", True
        out.append(line)
    if not seen:
        out.insert(0, "ModifyDeviceFiles: 0")
    return "\n".join(out) + "\n"


LINUX_DEV_MAJOR_LIMIT = 1 << 12
LINUX_DEV_MINOR_LIMIT = 1 << 20
LINUX_ID_LIMIT = (1 << 32) - 1


def _is_ascii_digits(text: str) -> bool:
    return bool(text) and text.isascii() and text.isdigit()


def _parse_ascii_uint(text: str, *, limit: int) -> Optional[int]:
    if not _is_ascii_digits(text):
        return None
    try:
        value = int(text)
    except ValueError:
        return None
    if value >= limit:
        return None
    return value


def forbidden_majors(facts: HostFacts) -> List[int]:
    """Majors owned by the original driver stack; no such node may be presented. The Rust driver
    registers "nvidia-uvm" itself when it stands in for that module, and that major is its own."""
    major_text, sep, minor_text = (facts.rust_uvm_rdev or "").strip().partition(":")
    major = _parse_ascii_uint(major_text, limit=LINUX_DEV_MAJOR_LIMIT) if sep else None
    minor = _parse_ascii_uint(minor_text, limit=LINUX_DEV_MINOR_LIMIT) if sep else None
    rust_uvm = major if major is not None and minor is not None else -1
    majors = {NVIDIA_MAJOR}
    majors.update(major for name, major in facts.chrdev_majors.items()
                  if name in ORIGINAL_CHRDEV_NAMES and major != rust_uvm)
    return sorted(majors)


def user_can_open(node: NodeInfo, user: Tuple[int, int]) -> bool:
    """Whether uid:gid (no supplementary groups) may open the node read-write."""
    uid, gid = user
    if uid == 0:
        return True
    shift = 6 if uid == node.uid else 3 if gid == node.gid else 0
    return (node.mode >> shift) & 6 == 6


def build_command(config: Config) -> List[str]:
    if config.strace_out is None:
        return list(config.command)
    return ["strace", "-f", "-o", config.strace_out, "-e", STRACE_FILTER, "--", *config.command]


def _mount(summary: str, source: Optional[str], target: str, fstype: Optional[str],
           flags: Sequence[str], data: Optional[str] = None) -> Step:
    return Step("mount", summary, detail={"source": source, "target": target, "fstype": fstype,
                                          "flags": list(flags), "data": data})


def _file(path: str, content: str, mode: int, summary: str) -> Step:
    return Step("write_file", summary, detail={"path": path, "mode": mode, "content": content})


def _mkdir(path: str, mode: int = 0o755) -> Step:
    return Step("mkdir", "create directory " + path, detail={"path": path, "mode": mode})


def _symlink(path: str, target: str) -> Step:
    return Step("symlink", "%s -> %s" % (path, target), detail={"path": path, "target": target})


def _bind_node(stage_dev: str, name: str, source: str, node: NodeInfo, what: str) -> List[Step]:
    """An empty file in the staged /dev and a bind mount of a host node over it.

    The mount is read-only: the libraries, run as root, can then not chown or chmod the host's node.
    That does not affect opening a device node for writing.
    """
    target = os.path.join(stage_dev, name)
    placeholder = _file(target, "", 0o644, "empty mount point for /dev/" + name)
    mount = _mount("bind %s (%s; %s) as /dev/%s" % (source, what, node.describe(), name),
                   source, target, None, ["bind"])
    protect = _mount("make /dev/%s read-only: chown and chmod fail on it" % name,
                     None, target, None, ["remount", "bind", "rdonly"])
    if not (node.exists and node.is_chr):
        placeholder.status = mount.status = protect.status = SOURCE_MISSING
    return [placeholder, mount, protect]


def _cover_steps(parent: str, cover: str, host_entries: Sequence[str],
                 staged_names: Sequence[str]) -> Tuple[List[Step], Step]:
    """Steps that let `cover` replace `parent` while keeping the host's entries.

    Neither procfs nor sysfs allows creating files, so a missing directory can
    only be presented by mounting a prepared directory over its parent. The
    host's parent is bind-mounted at <cover>/.host first, and every host entry
    that is not staged becomes a relative symlink into it. Returns the staging
    steps and the final recursive bind mount (to be executed last).
    """
    host_dir = os.path.join(cover, ".host")
    names = [name for name in host_entries if name not in staged_names]
    staging = [
        _mkdir(cover),
        _mkdir(host_dir),
        _mount("keep the host's %s reachable below the cover" % parent, parent, host_dir, None,
               ["bind"]),
        Step("symlink_farm", "%d symlinks %s/<entry> -> .host/<entry>" % (len(names), cover),
             detail={"directory": cover, "target_prefix": ".host/", "names": names}),
    ]
    final = _mount("cover %s with the staged directory (host entries appear as symlinks into "
                   "%s/.host; entries created later on the host do not appear)" % (parent, parent),
                   cover, parent, None, ["bind", "rec"])
    return staging, final


def build_plan(config: Config, facts: HostFacts) -> Plan:
    steps: List[Step] = []
    final_mounts: List[Step] = []
    problems: List[str] = []
    warnings: List[str] = []
    workdir = config.workdir
    stage_dev = os.path.join(workdir, "dev")
    blocked = forbidden_majors(facts)

    def check_source(path: str, what: str, required: bool) -> NodeInfo:
        node = facts.nodes[path]
        if not node.exists:
            if required:
                problems.append("%s %s does not exist" % (what, path))
        elif not node.is_chr:
            problems.append("%s %s is not a character device" % (what, path))
        elif node.major in blocked:
            problems.append("%s %s has major %d, which belongs to the original driver; "
                            "refusing to present it" % (what, path, node.major))
        elif config.user is not None and not user_can_open(node, config.user):
            problems.append("%s %s (%s) cannot be opened read-write by %d:%d; the Rust driver "
                            "must create it with a matching owner, group or mode (the launcher "
                            "never changes host nodes)" % ((what, path, node.describe())
                                                           + config.user))
        return node

    steps.append(Step("namespace", "unshare(CLONE_NEWNS); abort unless /proc/self/ns/mnt differs "
                      "from its value before the call and from the parent process's"))
    steps.append(_mount("make every mount private so nothing propagates to the host", None, "/",
                        None, ["rec", "private"]))
    if config.auto_workdir:
        steps.append(_mount("private tmpfs on the auto-created staging directory (reclaimed on "
                            "namespace exit)", "tmpfs", workdir, "tmpfs",
                            ["nosuid", "nodev", "noexec"], "mode=0755,size=4096k"))

    # --- /dev -------------------------------------------------------------
    steps.append(_mkdir(stage_dev))
    steps.append(_mount("fresh tmpfs for the namespace's /dev; nodev: a device node created "
                        "in it cannot be opened", "tmpfs", stage_dev, "tmpfs",
                        ["nosuid", "nodev", "noexec"], "mode=0755,size=1024k"))
    for name in GENERIC_NODES:
        source = "/dev/" + name
        steps.extend(_bind_node(stage_dev, name, source, facts.nodes[source], "generic node"))
    for name, target in DEV_SYMLINKS:
        steps.append(_symlink(os.path.join(stage_dev, name), target))
    steps.append(_mkdir(os.path.join(stage_dev, "pts")))
    steps.append(_mount("host pseudo-terminals", "/dev/pts", os.path.join(stage_dev, "pts"),
                        None, ["bind"]))
    steps.append(_mkdir(os.path.join(stage_dev, "shm")))
    steps.append(_mount("private, writable /dev/shm", "tmpfs", os.path.join(stage_dev, "shm"),
                        "tmpfs", ["nosuid", "nodev"], "mode=1777"))

    ctl = check_source(config.ctl_node, "control node", required=True)
    steps.extend(_bind_node(stage_dev, "nvidiactl", config.ctl_node, ctl, "Rust control node"))
    presented = {"nvidiactl": CTL_MINOR}
    for minor, path in sorted(config.gpu_nodes.items()):
        node = check_source(path, "GPU node %d" % minor, required=True)
        steps.extend(_bind_node(stage_dev, "nvidia%d" % minor, path, node, "Rust GPU node"))
        presented["nvidia%d" % minor] = minor

    uvm = check_source(config.uvm_node, "UVM node", required=False)
    if uvm.exists:
        steps.extend(_bind_node(stage_dev, "nvidia-uvm", config.uvm_node, uvm, "Rust UVM node"))
    else:
        steps.append(Step(
            "note", "/dev/nvidia-uvm is not presented: %s does not exist. libcuda's UVM setup "
            "(0x31cf1a..0x31cf27) then tries mknod(/dev/nvidia-uvm, <major of nvidia-uvm in "
            "/proc/devices>:0), which fails on the read-only /dev; its open fails with ENOENT "
            "and CUDA initialisation is expected to fail (error code not established)."
            % config.uvm_node, status=SKIPPED))

    if not config.gpu_nodes:
        steps.append(Step(
            "note", "/dev/nvidia-modeset is not presented: no --gpu-node given "
            "(control-node-only run)", status=SKIPPED))
    else:
        modeset = check_source(config.modeset_node, "modeset node", required=False)
        if modeset.exists:
            steps.extend(_bind_node(stage_dev, "nvidia-modeset", config.modeset_node, modeset,
                                    "Rust modeset node"))
        else:
            steps.append(Step(
                "note", "/dev/nvidia-modeset is not presented: %s does not exist. libcuda's Vulkan "
                "path opens /dev/nvidia-modeset (stock `vulkaninfo --summary` issues 142 ioctls on "
                "it, #172); without it vkEnumeratePhysicalDevices is expected to fail "
                "(ERROR_INITIALIZATION_FAILED)." % config.modeset_node, status=SKIPPED))

    steps.append(_mkdir(os.path.join(stage_dev, "char")))
    for name, minor in presented.items():
        steps.append(_symlink(os.path.join(stage_dev, "char", "%d:%d" % (NVIDIA_MAJOR, minor)),
                              "../" + name))
    steps.append(_mount("make the staged /dev read-only: mknod, remove and chmod fail in it",
                        None, stage_dev, None,
                        ["remount", "bind", "rdonly", "nosuid", "nodev", "noexec"]))

    # --- /proc/driver/nvidia ------------------------------------------------
    if facts.proc_driver_nvidia_exists:
        proc_nvidia = os.path.join(workdir, "proc-driver-nvidia")
        final_mounts.append(_mount("cover /proc/driver/nvidia (hides the original's files, "
                                   "including capabilities/)", proc_nvidia, "/proc/driver/nvidia",
                                   None, ["bind"]))
    else:
        cover = os.path.join(workdir, "proc-driver")
        proc_nvidia = os.path.join(cover, "nvidia")
        staging, final = _cover_steps("/proc/driver", cover, facts.proc_driver_entries,
                                      ["nvidia"])
        steps.extend(staging)
        final_mounts.append(final)
    steps.append(_mkdir(proc_nvidia))
    host_note = "copied from the host" if facts.params_text is not None else \
        "host file missing: only the four keys libcuda reads"
    steps.append(_file(os.path.join(proc_nvidia, "params"), render_params(facts.params_text),
                       0o444, "params with ModifyDeviceFiles: 0 (key list %s)" % host_note))
    steps.append(_mkdir(os.path.join(proc_nvidia, "gpus")))
    for minor, bdf in sorted(config.bdfs.items()):
        path = os.path.join(proc_nvidia, "gpus", bdf)
        steps.append(Step("mkdir", "create empty directory %s for GPU %d: numa_status stays "
                          "absent (ENOENT, as under the original); no information file"
                          % (path, minor), detail={"path": path, "mode": 0o555}))

    # --- /sys/module/<m>/initstate -------------------------------------------
    missing_modules = [m for m in MODULES if facts.module_initstate.get(m) is None]
    for module in MODULES:
        state = facts.module_initstate.get(module)
        if state is not None:
            steps.append(Step("note", "/sys/module/%s/initstate exists on the host (%r); left "
                              "alone" % (module, state), status=SKIPPED))
            if state != "live":
                warnings.append("/sys/module/%s/initstate reads %r, not 'live'" % (module, state))
    if missing_modules:
        cover = os.path.join(workdir, "sys-module")
        staging, final = _cover_steps("/sys/module", cover, facts.sys_module_entries,
                                      missing_modules)
        steps.extend(staging)
        for module in missing_modules:
            steps.append(_mkdir(os.path.join(cover, module)))
            steps.append(_file(os.path.join(cover, module, "initstate"), "live\n", 0o444,
                               "initstate for the absent module " + module))
        final_mounts.append(final)

    # --- nvidia-modprobe ------------------------------------------------------
    if facts.modprobe_exists:
        mask = os.path.join(workdir, "nvidia-modprobe-mask")
        steps.append(_file(mask, "", 0o644, "non-executable file to mask nvidia-modprobe"))
        final_mounts.append(_mount("mask %s so the libraries cannot run it (it would load "
                                   "modules and create nodes of the original driver)" % MODPROBE,
                                   mask, MODPROBE, None, ["bind"]))
    else:
        steps.append(Step("note", "%s does not exist; nothing to mask" % MODPROBE,
                          status=SKIPPED))

    steps.extend(final_mounts)
    steps.append(_mount("replace /dev; the host's /dev is no longer reachable by path",
                        stage_dev, "/dev", None, ["move"]))
    steps.append(Step("verify_dev", "stat every entry of /dev and /dev/char (no open): abort if "
                      "any has a major of the original driver, or if /dev/nvidiactl is not the "
                      "Rust control node",
                      detail={"forbidden_majors": blocked,
                              "ctl_rdev": [ctl.major, ctl.minor] if ctl.exists else None}))
    if config.auto_workdir:
        steps.append(Step("cleanup_workdir", "detach staging tmpfs and remove empty auto-created "
                          + workdir, detail={"path": workdir}))

    # --- environment, privileges, exec -----------------------------------------
    steps.append(Step("environment", "environment is inherited unchanged; the launcher sets no "
                      "variable", detail={"reported": dict(facts.env)}))
    if "LD_PRELOAD" in facts.env:
        warnings.append("LD_PRELOAD is set in the inherited environment; the run then does not "
                        "show unmodified library behaviour")
    if config.user is not None:
        uid, gid = config.user
        steps.append(Step("drop_privileges", "setgroups([%d]), setgid(%d), setuid(%d)"
                          % (gid, gid, uid), detail={"uid": uid, "gid": gid}))
    if config.strace_out is not None and facts.strace_path is None:
        problems.append("--strace-out given but strace is not in PATH")
    if not facts.params_text:
        warnings.append("host %s is not readable; using the four-key fallback" % PARAMS_PATH)
    command = build_command(config)
    steps.append(Step("exec", "execvp " + " ".join(command), detail={"argv": command}))
    return Plan(workdir=workdir, steps=steps, problems=problems, warnings=warnings)


def render_text(plan: Plan, dry_run: bool) -> str:
    lines = ["Mode: %s" % ("dry run (nothing is mounted, no device node is opened)" if dry_run
                           else "real"),
             "Staging directory: %s" % plan.workdir, ""]
    for index, step in enumerate(plan.steps, 1):
        lines.append("%2d. [%s] %s: %s" % (index, step.status, step.kind, step.summary))
        detail = step.detail
        if step.kind == "mount":
            lines.append("      mount(source=%s, target=%s, fstype=%s, flags=%s, data=%s)" % (
                detail["source"], detail["target"], detail["fstype"],
                "|".join(detail["flags"]), detail["data"]))
        elif step.kind == "write_file":
            content = str(detail["content"])
            shown = repr(content) if len(content) <= 40 else "%d lines" % content.count("\n")
            lines.append("      %s mode %04o content %s" % (detail["path"], detail["mode"], shown))
        elif step.kind == "environment":
            for name, value in sorted(dict(detail["reported"]).items()):
                lines.append("      inherited %s=%s" % (name, value))
    for title, items in (("Warnings", plan.warnings), ("Problems (real mode refuses)",
                                                       plan.problems)):
        if items:
            lines += ["", title + ":"] + ["  - " + item for item in items]
    return "\n".join(lines) + "\n"


# ---------------------------------------------------------------------------
# Real mode
# ---------------------------------------------------------------------------

def is_under(path: str, root: str) -> bool:
    return path == root or path.startswith(root.rstrip("/") + "/")


def check_stage_path(path: str, workdir: str) -> None:
    """Refuse any file operation that is not strictly below the staging directory."""
    if os.path.normpath(path) != path or not is_under(path, workdir) or path == workdir:
        raise LauncherError("refusing file operation outside the staging directory: " + path)


def check_mount_target(target: str, workdir: str) -> None:
    if os.path.normpath(target) != target:
        raise LauncherError("refusing mount on a non-normalised path: " + target)
    if target != "/" and target not in FINAL_MOUNT_TARGETS and not is_under(target, workdir):
        raise LauncherError("refusing mount on an unplanned target: " + target)


class Executor:
    """Applies a plan. Mounts are possible only after the namespace check passed."""

    def __init__(self, plan: Plan):
        self.plan = plan
        self.workdir = plan.workdir
        self.in_private_namespace = False
        self.workdir_tmpfs_mounted = False
        self.workdir_removed = False
        self.libc = ctypes.CDLL(None, use_errno=True)

    def run(self) -> None:
        for step in self.plan.steps:
            if step.status == PLANNED:
                getattr(self, "do_" + step.kind)(step.detail)

    def do_namespace(self, _detail: Dict[str, object]) -> None:
        before = os.readlink("/proc/self/ns/mnt")
        try:
            parent = os.readlink("/proc/%d/ns/mnt" % os.getppid())
        except OSError:
            # The spawning process can already be gone or invisible when the
            # launcher is started through a container-runtime or supervisor
            # chain (e.g. `incus exec`/`docker exec`, systemd wrappers):
            # getppid() may report pid 0 or a pid without a /proc entry.
            # This comparison only proves that unshare() below created a new
            # namespace, so the namespace's init is a safe stand-in for the
            # original mount namespace.
            try:
                parent = os.readlink("/proc/1/ns/mnt")
            except OSError:
                # Another user's namespace links can also be unreadable
                # (hidepid / ptrace checks): degrade to the self-comparison,
                # which alone still proves that unshare() took effect.
                parent = before
        if self.libc.unshare(CLONE_NEWNS) != 0:
            raise LauncherError("unshare(CLONE_NEWNS): " + os.strerror(ctypes.get_errno()))
        now = os.readlink("/proc/self/ns/mnt")
        if now in (before, parent):
            raise LauncherError("still in the original mount namespace (%s); aborting before "
                                "any mount" % now)
        self.in_private_namespace = True

    def do_mount(self, detail: Dict[str, object]) -> None:
        if not self.in_private_namespace:
            raise LauncherError("mount requested before the namespace check; aborting")
        target = str(detail["target"])
        check_mount_target(target, self.workdir)
        flags = 0
        for name in detail["flags"]:
            flags |= MOUNT_FLAGS[name]
        if "remount" in detail["flags"]:
            # In a user namespace the kernel refuses a remount that drops one of these. statvfs() reports
            # them with the values mount() takes.
            flags |= os.statvfs(target).f_flag & (os.ST_NOSUID | os.ST_NODEV | os.ST_NOEXEC)
        source, fstype, data = (None if detail[key] is None else str(detail[key]).encode()
                                for key in ("source", "fstype", "data"))
        if self.libc.mount(source, target.encode(), fstype, ctypes.c_ulong(flags), data) != 0:
            raise LauncherError("mount on %s failed: %s" % (target,
                                                            os.strerror(ctypes.get_errno())))
        if target == self.workdir and detail.get("fstype") == "tmpfs":
            self.workdir_tmpfs_mounted = True

    def do_mkdir(self, detail: Dict[str, object]) -> None:
        path = str(detail["path"])
        check_stage_path(path, self.workdir)
        os.mkdir(path)
        os.chmod(path, int(detail["mode"]))

    def do_write_file(self, detail: Dict[str, object]) -> None:
        path = str(detail["path"])
        check_stage_path(path, self.workdir)
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
        with os.fdopen(fd, "w", encoding="ascii") as handle:
            handle.write(str(detail["content"]))
            os.fchmod(handle.fileno(), int(detail["mode"]))

    def do_symlink(self, detail: Dict[str, object]) -> None:
        path = str(detail["path"])
        check_stage_path(path, self.workdir)
        os.symlink(str(detail["target"]), path)

    def do_symlink_farm(self, detail: Dict[str, object]) -> None:
        for name in detail["names"]:
            self.do_symlink({"path": os.path.join(str(detail["directory"]), name),
                             "target": str(detail["target_prefix"]) + name})

    def do_verify_dev(self, detail: Dict[str, object]) -> None:
        forbidden = set(detail["forbidden_majors"])
        entries = ["/dev/" + name for name in os.listdir("/dev")]
        entries += ["/dev/char/" + name for name in os.listdir("/dev/char")]
        for path in entries:
            node = stat_node(path)
            if node.exists and node.is_chr and node.major in forbidden:
                raise LauncherError("%s is a node of the original driver (%d:%d); aborting"
                                    % (path, node.major, node.minor))
        ctl = stat_node("/dev/nvidiactl")
        if [ctl.major, ctl.minor] != detail["ctl_rdev"] or not ctl.is_chr:
            raise LauncherError("/dev/nvidiactl is not the Rust control node (%s); aborting"
                                % ctl.describe())

    def do_cleanup_workdir(self, detail: Dict[str, object]) -> None:
        if not self.in_private_namespace:
            raise LauncherError("workdir cleanup requested before the namespace check; aborting")
        path = str(detail["path"])
        if os.path.normpath(path) != path or path != self.workdir:
            raise LauncherError("refusing workdir cleanup on unexpected path: " + path)
        if not self.workdir_tmpfs_mounted:
            raise LauncherError("refusing workdir cleanup without a mounted staging tmpfs: " + path)
        if self.libc.umount2(path.encode(), ctypes.c_int(MNT_DETACH)) != 0:
            raise LauncherError("umount2(%s, MNT_DETACH) failed: %s"
                                % (path, os.strerror(ctypes.get_errno())))
        self.workdir_tmpfs_mounted = False
        try:
            os.rmdir(path)
        except OSError as exc:
            raise LauncherError("failed to remove auto-created staging directory %s: %s"
                                % (path, exc)) from exc
        self.workdir_removed = True

    def do_environment(self, _detail: Dict[str, object]) -> None:
        pass

    def do_drop_privileges(self, detail: Dict[str, object]) -> None:
        uid, gid = int(detail["uid"]), int(detail["gid"])
        os.setgroups([gid])
        os.setgid(gid)
        os.setuid(uid)

    def do_exec(self, detail: Dict[str, object]) -> None:
        argv = [str(arg) for arg in detail["argv"]]
        sys.stdout.flush()
        os.execvp(argv[0], argv)


def _cleanup_auto_workdir(workdir: str, executor: Optional[Executor] = None) -> None:
    """Best-effort cleanup for an auto-created workdir when real mode aborts before exec."""
    if executor is not None and executor.workdir_tmpfs_mounted:
        try:
            if executor.libc.umount2(workdir.encode(), ctypes.c_int(MNT_DETACH)) == 0:
                executor.workdir_tmpfs_mounted = False
        except OSError:
            pass
    if executor is None or not executor.workdir_removed:
        try:
            os.rmdir(workdir)
            if executor is not None:
                executor.workdir_removed = True
        except OSError:
            pass


def run_real(config: Config) -> None:
    executor: Optional[Executor] = None
    try:
        if os.path.exists(config.workdir):
            if os.listdir(config.workdir):
                raise LauncherError("--workdir %s is not empty" % config.workdir)
        else:
            os.mkdir(config.workdir, 0o700)
        plan = build_plan(config, gather_host_facts(config))
        sys.stderr.write(render_text(plan, dry_run=False))
        if plan.problems:
            raise LauncherError("refusing to run: " + "; ".join(plan.problems))
        executor = Executor(plan)
        executor.run()
    finally:
        if config.auto_workdir:
            _cleanup_auto_workdir(config.workdir, executor)


# ---------------------------------------------------------------------------
# Command line
# ---------------------------------------------------------------------------

def parse_indexed(values: Sequence[str], option: str) -> Dict[int, str]:
    """Parse repeated N=VALUE options; N is a GPU minor number (0..254)."""
    result: Dict[int, str] = {}
    for value in values:
        index, sep, rest = value.partition("=")
        minor = _parse_ascii_uint(index, limit=CTL_MINOR) if sep else None
        if minor is None or not rest:
            raise LauncherError("%s expects N=VALUE with N in 0..254, got %r" % (option, value))
        if minor in result:
            raise LauncherError("%s given twice for minor %s" % (option, index))
        result[minor] = rest
    return result


def parse_user(value: Optional[str]) -> Optional[Tuple[int, int]]:
    if value is None:
        return None
    uid_text, sep, gid_text = value.partition(":")
    uid = _parse_ascii_uint(uid_text, limit=LINUX_ID_LIMIT) if sep else None
    gid = _parse_ascii_uint(gid_text, limit=LINUX_ID_LIMIT) if sep else None
    if uid is None or gid is None:
        raise LauncherError("--user expects numeric UID:GID, got %r" % value)
    return uid, gid


def make_config(args: argparse.Namespace) -> Config:
    gpu_nodes = parse_indexed(args.gpu_node, "--gpu-node")
    if not gpu_nodes and not getattr(args, "allow_no_gpu", False):
        raise LauncherError(
            "at least one --gpu-node N=PATH is required (e.g. "
            "--gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 --bdf 0=0000:01:00.0); "
            "pass --allow-no-gpu to run with only /dev/nvidiactl"
        )
    bdfs = parse_indexed(args.bdf, "--bdf")
    for minor, bdf in bdfs.items():
        if not BDF_RE.match(bdf):
            raise LauncherError("--bdf %d=%s is not a PCI address like 0000:b3:00.0" % (minor, bdf))
        if minor not in gpu_nodes:
            raise LauncherError("--bdf given for minor %d, which has no --gpu-node" % minor)
    if len(set(bdfs.values())) != len(bdfs):
        raise LauncherError("--bdf: the same PCI address is given for two minors")
    for path in [args.ctl_node, args.uvm_node, args.modeset_node, *gpu_nodes.values()]:
        if not os.path.isabs(path) or os.path.normpath(path) != path:
            raise LauncherError("node path must be absolute and normalised: %r" % path)
    if not args.command:
        raise LauncherError("no command given; put it after --")
    if args.json and not args.dry_run:
        raise LauncherError("--json is only meaningful with --dry-run")
    user = parse_user(args.user)
    auto_workdir = args.workdir is None
    if not auto_workdir:
        workdir = os.path.realpath(args.workdir)
    elif args.dry_run:
        workdir = os.path.join(os.path.realpath(tempfile.gettempdir()),
                               "rmapi-ns-XXXXXXXX")  # not created
    else:
        temp_root = os.path.realpath(tempfile.gettempdir())
        if any(is_under(temp_root, root) for root in HOST_PSEUDO_ROOTS):
            raise LauncherError("--workdir must not be under /dev, /proc or /sys: " + temp_root)
        workdir = os.path.realpath(tempfile.mkdtemp(prefix="rmapi-ns-"))
    if any(is_under(workdir, root) for root in HOST_PSEUDO_ROOTS):
        if auto_workdir and not args.dry_run:
            _cleanup_auto_workdir(workdir)
        raise LauncherError("--workdir must not be under /dev, /proc or /sys: " + workdir)
    return Config(ctl_node=args.ctl_node, gpu_nodes=gpu_nodes, uvm_node=args.uvm_node,
                  modeset_node=args.modeset_node, bdfs=bdfs,
                  workdir=workdir, user=user, strace_out=args.strace_out,
                  command=list(args.command), auto_workdir=auto_workdir)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Run a command in a private mount namespace that presents the Rust driver's "
                    "nodes as /dev/nvidiactl, /dev/nvidia<N>, /dev/nvidia-uvm and "
                    "/dev/nvidia-modeset.")
    parser.add_argument("--ctl-node", default=DEFAULT_CTL_NODE,
                        help="Rust control node (default %(default)s)")
    parser.add_argument("--gpu-node", action="append", default=[], metavar="N=PATH",
                        help="Rust per-GPU node presented as /dev/nvidia<N>; repeatable")
    parser.add_argument("--allow-no-gpu", action="store_true",
                        help="allow running with no --gpu-node (control-node-only testing; the "
                             "modeset node is then not presented)")
    parser.add_argument("--uvm-node", default=DEFAULT_UVM_NODE,
                        help="Rust UVM node; optional, skipped when absent (default %(default)s)")
    parser.add_argument("--modeset-node", default=DEFAULT_MODESET_NODE,
                        help="Rust modeset node presented as /dev/nvidia-modeset; optional, "
                             "skipped when absent (default %(default)s)")
    parser.add_argument("--bdf", action="append", default=[], metavar="N=BDF",
                        help="PCI address of GPU N, for /proc/driver/nvidia/gpus/<bdf>; repeatable")
    parser.add_argument("--workdir", help="empty or new caller-managed directory for the staged "
                                          "files (default: a temporary directory backed by a "
                                          "namespace-private tmpfs, removed before exec)")
    parser.add_argument("--user", metavar="UID:GID",
                        help="drop to this numeric uid:gid before exec; the Rust nodes must then "
                             "be openable by it")
    parser.add_argument("--strace-out", metavar="FILE",
                        help="wrap the command in strace -f (node-related syscalls) writing FILE")
    parser.add_argument("--dry-run", action="store_true",
                        help="print the plan and change nothing")
    parser.add_argument("--json", action="store_true", help="with --dry-run: print JSON")
    parser.add_argument("--self-check", action="store_true",
                        help="run the built-in checks of plan construction and exit")
    parser.add_argument("command", nargs=argparse.REMAINDER, help="command to run, after --")
    return parser


def main(argv: Sequence[str]) -> int:
    args = build_parser().parse_args(argv)
    if args.self_check:
        self_check()
        print("self-check passed")
        return 0
    if args.command[:1] == ["--"]:
        args.command = args.command[1:]
    try:
        if not args.dry_run and os.geteuid() != 0:
            raise LauncherError("real mode needs root (mount namespace and mounts); use "
                                "--dry-run to see the plan")
        config = make_config(args)
        if not args.dry_run:
            run_real(config)
            return 1  # not reached: the plan ends in exec
        plan = build_plan(config, gather_host_facts(config))
    except LauncherError as error:
        sys.stderr.write("rmapi_namespace_launcher: %s\n" % error)
        return 2
    if args.json:
        json.dump(dict(plan.to_json(), mode="dry-run"), sys.stdout, indent=2)
        sys.stdout.write("\n")
    else:
        sys.stdout.write(render_text(plan, dry_run=True))
    return 0


# ---------------------------------------------------------------------------
# Self-check: pure functions only; no mount, no device node is opened
# ---------------------------------------------------------------------------

def self_check() -> None:
    work = "/tmp/rmapi-ns-selfcheck"
    rust = NodeInfo(True, True, 10, 120, 0o600, 0, 0)
    generic = {"/dev/" + name: NodeInfo(True, True, 1, 3, 0o666, 0, 0) for name in GENERIC_NODES}

    def facts(**changes) -> HostFacts:
        base = HostFacts(
            nodes={DEFAULT_CTL_NODE: rust, "/dev/rs-gpu0": rust,
                   DEFAULT_UVM_NODE: NodeInfo(False), DEFAULT_MODESET_NODE: NodeInfo(False),
                   **generic},
            params_text="RmLogonRC: 1\nModifyDeviceFiles: 1\nDeviceFileMode: 438\n",
            proc_driver_nvidia_exists=True, proc_driver_entries=["nvidia", "rtc"],
            module_initstate={"nvidia": "live", "nvidia_uvm": "live"},
            sys_module_entries=["kernel", "nvidia", "nvidia_uvm"],
            chrdev_majors={"misc": 10, "nvidia": 195, "nvidia-uvm": 510},
            rust_uvm_rdev=None, modprobe_exists=False, strace_path="/usr/bin/strace", env={})
        return dataclasses.replace(base, **changes)

    def config(**changes) -> Config:
        base = Config(ctl_node=DEFAULT_CTL_NODE, gpu_nodes={0: "/dev/rs-gpu0"},
                      uvm_node=DEFAULT_UVM_NODE, modeset_node=DEFAULT_MODESET_NODE,
                      bdfs={0: "0000:b3:00.0"}, workdir=work,
                      user=None, strace_out=None, command=["/bin/true"])
        return dataclasses.replace(base, **changes)

    def mounts(plan: Plan) -> List[Dict[str, object]]:
        return [s.detail for s in plan.steps if s.kind == "mount" and s.status == PLANNED]

    # Host like the development machine, Rust nodes present, no UVM node.
    plan = build_plan(config(), facts())
    assert plan.problems == [], plan.problems
    assert plan.steps[0].kind == "namespace" and plan.steps[-1].kind == "exec"
    targets = [m["target"] for m in mounts(plan)]
    assert targets[0] == "/" and targets[-1] == "/dev", targets
    assert "/proc/driver/nvidia" in targets and "/sys/module" not in targets
    for target in targets:
        check_mount_target(str(target), work)
    dev_tmpfs = next(m for m in mounts(plan) if m["target"] == work + "/dev")
    assert "nodev" in dev_tmpfs["flags"] and dev_tmpfs["fstype"] == "tmpfs"
    kinds = [(s.kind, s.detail.get("flags")) for s in plan.steps]
    assert kinds.index(("mount", ["remount", "bind", "rdonly", "nosuid", "nodev", "noexec"])) \
        < kinds.index(("mount", ["move"]))
    links = {s.detail["path"]: s.detail["target"] for s in plan.steps if s.kind == "symlink"}
    assert links[work + "/dev/char/195:255"] == "../nvidiactl"
    assert links[work + "/dev/char/195:0"] == "../nvidia0"
    files = {s.detail["path"]: s.detail["content"] for s in plan.steps if s.kind == "write_file"}
    assert files[work + "/proc-driver-nvidia/params"] == \
        "RmLogonRC: 1\nModifyDeviceFiles: 0\nDeviceFileMode: 438\n"
    for step in plan.steps:
        if step.kind in ("mkdir", "write_file", "symlink"):
            check_stage_path(str(step.detail["path"]), work)
    assert any(s.kind == "note" and "nvidia-uvm is not presented" in s.summary for s in plan.steps)
    assert any(s.kind == "note" and "nvidia-modeset is not presented" in s.summary for s in plan.steps)
    assert not any("numa_status" in str(s.detail.get("path", "")) for s in plan.steps)
    json.dumps(plan.to_json())
    render_text(plan, dry_run=True)

    # Rust nodes absent: steps are marked and real mode would refuse.
    missing = dict(facts().nodes, **{DEFAULT_CTL_NODE: NodeInfo(False),
                                     "/dev/rs-gpu0": NodeInfo(False)})
    plan = build_plan(config(), facts(nodes=missing))
    assert len(plan.problems) == 2, plan.problems
    assert sum(s.status == SOURCE_MISSING for s in plan.steps) == 6

    # A node of the original driver is never presented.
    original = dict(facts().nodes, **{DEFAULT_CTL_NODE: NodeInfo(True, True, 195, 255, 0o666)})
    assert "original driver" in build_plan(config(), facts(nodes=original)).problems[0]
    uvm_original = dict(facts().nodes, **{DEFAULT_UVM_NODE: NodeInfo(True, True, 510, 0, 0o666)})
    assert "original driver" in build_plan(config(), facts(nodes=uvm_original)).problems[0]
    modeset_original = dict(facts().nodes,
                            **{DEFAULT_MODESET_NODE: NodeInfo(True, True, 195, 254, 0o666)})
    assert "original driver" in build_plan(config(), facts(nodes=modeset_original)).problems[0]

    # Original driver not loaded: procfs and sysfs parents are covered.
    plan = build_plan(config(), facts(params_text=None, proc_driver_nvidia_exists=False,
                                      module_initstate={"nvidia": None, "nvidia_uvm": None},
                                      sys_module_entries=["kernel"], chrdev_majors={"misc": 10}))
    targets = [m["target"] for m in mounts(plan)]
    assert "/proc/driver" in targets and "/sys/module" in targets
    assert "/proc/driver/nvidia" not in targets
    files = {s.detail["path"]: s.detail["content"] for s in plan.steps if s.kind == "write_file"}
    assert files[work + "/sys-module/nvidia_uvm/initstate"] == "live\n"
    assert files[work + "/proc-driver/nvidia/params"].startswith("ModifyDeviceFiles: 0\n")
    farms = {s.detail["directory"]: s.detail["names"] for s in plan.steps
             if s.kind == "symlink_farm"}
    assert farms == {work + "/proc-driver": ["rtc"], work + "/sys-module": ["kernel"]}

    # Privilege drop, strace wrapper, nvidia-modprobe mask, UVM node present.
    plan = build_plan(config(user=(1000, 1000), strace_out="/tmp/x.strace"),
                      facts(modprobe_exists=True))
    assert len(plan.problems) == 2 and "cannot be opened" in plan.problems[0]
    assert plan.steps[-2].kind == "drop_privileges"
    assert plan.steps[-1].detail["argv"][:4] == ["strace", "-f", "-o", "/tmp/x.strace"]
    assert MODPROBE in [m["target"] for m in mounts(plan)]
    assert user_can_open(NodeInfo(True, True, 10, 1, 0o660, 0, 1000), (1000, 1000))
    assert not user_can_open(NodeInfo(True, True, 10, 1, 0o640, 0, 1000), (1000, 1000))
    with_uvm = dict(facts().nodes, **{DEFAULT_UVM_NODE: rust})
    plan = build_plan(config(), facts(nodes=with_uvm))
    assert work + "/dev/nvidia-uvm" in [m["target"] for m in mounts(plan)]
    with_modeset = dict(facts().nodes, **{DEFAULT_MODESET_NODE: rust})
    plan = build_plan(config(), facts(nodes=with_modeset))
    assert work + "/dev/nvidia-modeset" in [m["target"] for m in mounts(plan)]
    assert not any(s.kind == "note" and "nvidia-modeset is not presented" in s.summary
                   for s in plan.steps)
    # Control-node-only run (--allow-no-gpu): the modeset node is not presented even when present,
    # and its source is not validated (a root-only node must not block a --user run).
    plan = build_plan(config(gpu_nodes={}, bdfs={}), facts(nodes=with_modeset))
    assert work + "/dev/nvidia-modeset" not in [m["target"] for m in mounts(plan)]
    assert any(s.kind == "note" and "control-node-only run" in s.summary for s in plan.steps)
    plan = build_plan(config(gpu_nodes={}, bdfs={}, user=(1000, 1000)), facts(nodes=with_modeset))
    assert not any("modeset" in problem for problem in plan.problems), plan.problems

    # Guards and parsers.
    for bad in ("/dev/null", "/proc/driver/x", work, work + "/../etc", "/tmp/other/file"):
        try:
            check_stage_path(bad, work)
        except LauncherError:
            continue
        raise AssertionError("check_stage_path accepted " + bad)
    for bad in ("/etc", "/dev/shm", "/sys/module/nvidia"):
        try:
            check_mount_target(bad, work)
        except LauncherError:
            continue
        raise AssertionError("check_mount_target accepted " + bad)
    assert parse_indexed(["0=/a", "3=/b"], "--gpu-node") == {0: "/a", 3: "/b"}
    for bad in (["x=/a"], ["²=/a"], ["255=/a"], ["9" * 5000 + "=/a"], ["0"], ["0=/a", "0=/b"]):
        try:
            parse_indexed(bad, "--gpu-node")
        except LauncherError:
            continue
        raise AssertionError("parse_indexed accepted %r" % bad)
    assert parse_user("1000:1000") == (1000, 1000) and parse_user(None) is None
    assert parse_user("4294967294:4294967294") == (4294967294, 4294967294)
    for bad in ("²:0", "0:²", "abc:0", "4294967295:0", "0:4294967295", "9" * 5000 + ":0", "0"):
        try:
            parse_user(bad)
        except LauncherError:
            continue
        raise AssertionError("parse_user accepted %r" % bad)
    assert parse_chrdev_majors("Character devices:\n 10 misc\n195 nvidia\n\nBlock devices:\n"
                               "  8 sd\n") == {"misc": 10, "nvidia": 195}
    assert render_params("A: 1\n") == "ModifyDeviceFiles: 0\nA: 1\n"
    assert forbidden_majors(facts()) == [195, 510]
    for bad_rdev in ("", "bad\n", "510\n", "510:bad\n", "²:0\n", "510:1048576\n", "4096:0\n", "9" * 5000 + ":0\n"):
        assert forbidden_majors(facts(rust_uvm_rdev=bad_rdev)) == [195, 510], bad_rdev
    assert forbidden_majors(facts(rust_uvm_rdev="510:1048575\n")) == [195]
    # The Rust driver stands in for nvidia-uvm: the same node is presented.
    stand_in = facts(nodes=uvm_original, rust_uvm_rdev="510:0\n")
    assert forbidden_majors(stand_in) == [195]
    plan = build_plan(config(), stand_in)
    assert plan.problems == []
    assert [m["flags"] for m in mounts(plan) if m["target"] == work + "/dev/nvidia-uvm"] == \
        [["bind"], ["remount", "bind", "rdonly"]]

    # Omitting --gpu-node fails with a clear usage error unless --allow-no-gpu is passed (#57).
    parser = build_parser()
    no_gpu_args = parser.parse_args(["--dry-run", "--", "/bin/true"])
    no_gpu_args.command = no_gpu_args.command[1:]
    try:
        make_config(no_gpu_args)
    except LauncherError as exc:
        assert "--gpu-node" in str(exc), str(exc)
    else:
        raise AssertionError("make_config accepted empty --gpu-node without --allow-no-gpu")
    allowed_args = parser.parse_args(["--dry-run", "--allow-no-gpu", "--", "/bin/true"])
    allowed_args.command = allowed_args.command[1:]
    allowed_cfg = make_config(allowed_args)
    assert allowed_cfg.gpu_nodes == {} and allowed_cfg.auto_workdir

    explicit_args = parser.parse_args(
        ["--dry-run", "--allow-no-gpu", "--workdir", work, "--", "/bin/true"]
    )
    explicit_args.command = explicit_args.command[1:]
    assert not make_config(explicit_args).auto_workdir

    # Auto-created workdir mounts a private tmpfs and cleans up before drop_privileges/exec.
    auto_plan = build_plan(config(auto_workdir=True, user=(1000, 1000)), facts())
    auto_mounts = mounts(auto_plan)
    assert auto_mounts[0]["target"] == "/"
    assert auto_mounts[1]["target"] == work and auto_mounts[1]["fstype"] == "tmpfs"
    assert auto_mounts[-1]["target"] == "/dev"
    step_kinds = [s.kind for s in auto_plan.steps]
    assert step_kinds.index("verify_dev") < step_kinds.index("cleanup_workdir")
    assert step_kinds.index("cleanup_workdir") < step_kinds.index("drop_privileges")
    assert step_kinds.index("drop_privileges") < step_kinds.index("exec")
    # Caller-managed --workdir keeps neither tmpfs on workdir nor cleanup_workdir.
    manual_plan = build_plan(config(auto_workdir=False), facts())
    assert not any(m["target"] == work for m in mounts(manual_plan))
    assert not any(s.kind == "cleanup_workdir" for s in manual_plan.steps)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
