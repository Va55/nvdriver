# SPDX-License-Identifier: MIT
"""Pinned llama.cpp inference workloads for driver_bench.py."""

from contextlib import contextmanager
import ctypes
from dataclasses import dataclass
import fcntl
import hashlib
from http.client import HTTPException
import json
import os
from pathlib import Path, PurePosixPath
import platform
import re
import shutil
import stat
import sys
import tarfile
import tempfile
import time
from urllib.request import Request, urlopen

from compare_performance_evidence import number
from evidence_json import loads
from llama_cpp_load import CUDA_WEIGHTS, LOAD_MS, MIB, model_shards
from llama_cpp_parity import _has_model_offload, greedy_output_digest

TAG = "b13304"  # PIN: llama.cpp release
RELEASE = f"https://github.com/ggml-org/llama.cpp/releases/download/{TAG}/"


@dataclass(frozen=True)
class Artifact:
    name: str
    url: str
    size: int | None
    sha256: str | None


MODEL = "qwen2.5-1.5b-instruct-q4_k_m.gguf"
CUDA = f"llama-{TAG}-bin-ubuntu-cuda-12.8-x64.tar.gz"
CUDART = f"cudart-{CUDA}"
VULKAN = f"llama-{TAG}-bin-ubuntu-vulkan-x64.tar.gz"
MANIFEST = {
    "model": Artifact(MODEL,
                      f"https://huggingface.co/Qwen/Qwen2.5-1.5B-Instruct-GGUF/resolve/main/{MODEL}",
                      1117320736, "6a1a2eb6d15622bf3c96857206351ba97e1af16c30d7a74ee38970e434e9407e"),
    "cuda": Artifact(CUDA, RELEASE + CUDA, 241569408,
                     "4608f69e25a100abf69f96a44d44cbf5adb0fc35ff8af2608d1a48ca75211772"),
    "cudart": Artifact(CUDART, RELEASE + CUDART, 594379494,
                       "31cce14f8f3aa2f7dc7132718cb456acb3845d3e9771482847c13b0c452c5590"),
    "vulkan": Artifact(VULKAN, RELEASE + VULKAN, 28818510,
                       "2758f180d2ef525e76e9204e47148f381c5c2640f6a83dcb147ea5c733c6219a"),
    "source": Artifact(f"llama.cpp-{TAG}.tar.gz",
                       f"https://github.com/ggml-org/llama.cpp/archive/refs/tags/{TAG}.tar.gz",
                       41118327, "cc53715c61b890da95071f42ce35d8dcb923e7bcc64f9116d91ddf6531644b52"),
}
DEFAULT_DOWNLOAD_BYTES = sum(MANIFEST[key].size for key in ("model", "cuda", "cudart"))
OPT_IN_COST = "downloads ~2 GB and takes several minutes"
DISCLAIMER = (
    "The LLM test is an end-to-end indicator, not a driver micro-benchmark. "
    "The default workload uses a pinned third-party llama.cpp build and model.",
    "Compare pp512/tg128 speed and the output hash across drivers. load_ms depends on storage and page cache. "
    "The tool reads the model once first, but cannot confirm it stayed cached, so load_ms is not ranked.",
)

RATES = {(512, 0): "pp512_tps", (0, 128): "tg128_tps"}
METRICS = (*RATES.values(), "load_ms", "cuda_model_mib")
PROMPT = "Explain why GPUs accelerate matrix multiplication in two sentences:"
VRAM_HEADROOM = 512 * MIB
CUDA_NO_KERNEL = re.compile(r"no kernel image is available|cuda(?: error|Error)\s*[:=]?\s*209\b"
                            r"|cudaErrorNoKernelImageForDevice|CUDA_ERROR_NO_BINARY_FOR_GPU", re.I)
OUT_OF_MEMORY = re.compile(r"out of (?:device )?memory|ErrorOutOfDeviceMemory|"
                           r"VK_ERROR_OUT_OF_DEVICE_MEMORY|unable to allocate .*buffer", re.I)


class Skip(Exception):
    pass


class NoCudaKernel(Exception):
    pass


@dataclass(frozen=True)
class Runtime:
    bench: Path
    completion: Path
    libraries: tuple
    tag: str
    origin: str


def file_chunks(path):
    with path.open("rb") as stream:
        yield from iter(lambda: stream.read(MIB), b"")


def sha256(path):
    digest = hashlib.sha256()
    for chunk in file_chunks(path):
        digest.update(chunk)
    return digest.hexdigest()


def tighten(path, info):
    """Remove group and other write permission from a path this user owns."""
    path.chmod(stat.S_IMODE(info.st_mode) & ~0o022)


def private_dir(path):
    """Create the cache owner-only, or tighten an existing one the user owns.

    Cached archives are checked by hash, but extracted programs and libraries
    are reused and executed, so nobody else may be able to change them. A
    directory that another user owns, or a symlink, is refused.
    """
    path = path.absolute()
    if ".." in path.parts or path == path.parent:
        raise Skip("Choose a dedicated --cache-dir without parent references")
    # Check from the root down: a replaceable parent defeats every check on a cached binary.
    for parent in reversed(path.parents):
        try:
            info = parent.lstat()
        except FileNotFoundError:
            parent.mkdir(mode=0o700, exist_ok=True)
            info = parent.lstat()
        if (not stat.S_ISDIR(info.st_mode) or info.st_uid not in (0, os.geteuid()) or
                (info.st_mode & 0o022 and not info.st_mode & stat.S_ISVTX)):
            raise Skip(f"Unsafe cache parent {parent}. Choose a real directory owned by this user "
                       "or root that others cannot write, or a sticky temporary directory")
    path.mkdir(mode=0o700, exist_ok=True)
    info = path.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & stat.S_ISVTX:
        raise Skip(f"{path} must be a real directory owned by this user that others cannot write. "
                   "Fix its owner and permissions or choose another --cache-dir")
    if info.st_mode & 0o022:
        try:
            tighten(path, info)
        except OSError as exc:
            raise Skip(f"{path} is writable by others and could not be tightened ({exc}). "
                       "Fix its permissions or choose another --cache-dir") from exc
        print(f"Tightened {path} to owner-only write", file=sys.stderr, flush=True)


def tree_state(path):
    """Classify a cached tree without changing it.

    "private": owned by this user with no group/other write anywhere.
    "writable": owned by this user, but something in it is or was writable by
    others, so its contents can no longer be vouched for.
    "foreign": not a real directory, owned by someone else, or has a link that
    leaves the tree.
    """
    owner = os.geteuid()
    root = Path(path)
    if root.is_symlink() or not root.is_dir():
        return "foreign"
    resolved = root.resolve()
    state = "private"
    for current, directories, files in os.walk(path):
        for entry in (Path(current), *(Path(current, name) for name in (*directories, *files))):
            info = entry.lstat()
            if info.st_uid != owner:
                return "foreign"
            if stat.S_ISLNK(info.st_mode):
                if not entry.resolve().is_relative_to(resolved):
                    return "foreign"
            elif info.st_mode & 0o022:
                state = "writable"
    return state


def secure_tree(path):
    """Make a tree this tool just created owner-only: dirs 0700, no group/other write."""
    for current, directories, files in os.walk(path):
        for name in (*directories, *files):
            entry = Path(current, name)
            info = entry.lstat()
            if stat.S_ISDIR(info.st_mode):
                entry.chmod(0o700)
            elif not stat.S_ISLNK(info.st_mode):
                tighten(entry, info)
    Path(path).chmod(0o700)


def reusable_tree(path):
    """True if a cached tree may be run as it is, False if it was removed.

    A tree that was ever group/other writable is not made trustworthy by
    removing the write bits, so it is deleted and the caller rebuilds it from
    the hash-verified archive.
    """
    state = tree_state(path)
    if state == "foreign":
        raise RuntimeError(f"{path} is not private to this user (owner, symlink or location), "
                           "so its programs will not be run. Remove it and run again")
    if state == "writable":
        print(f"Removing {path}: it was writable by others, so it is rebuilt from the "
              "verified download", file=sys.stderr, flush=True)
        shutil.rmtree(path)
        return False
    return True


def open_owned(path, flags):
    """Open a regular file this user owns without following a final symlink.

    O_NONBLOCK keeps a planted FIFO from blocking the open before the type
    check; it is cleared again once the descriptor is known to be a file.
    """
    fd = os.open(path, flags | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK, 0o600)
    info = os.fstat(fd)
    if not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid():
        os.close(fd)
        raise PermissionError(f"{path} is not a regular file owned by this user")
    os.set_blocking(fd, True)
    return fd


def read_owned(path, copy=None, limit=None):
    """Hash a cached file through one descriptor that did not follow a symlink.

    With copy, the same bytes are written there, so a caller can use exactly
    what was hashed instead of reopening the cache entry by its name.
    """
    try:
        fd = open_owned(path, os.O_RDONLY)
    except OSError as exc:
        raise Skip(f"{path} is not a regular file owned by this user ({exc}). "
                   "Remove it or choose another --cache-dir") from exc
    digest, size = hashlib.sha256(), 0
    with os.fdopen(fd, "rb") as stream:
        while chunk := stream.read(MIB):
            digest.update(chunk)
            size += len(chunk)
            if copy is not None and (limit is None or size <= limit):
                copy.write(chunk)
    return size, digest.hexdigest()


@contextmanager
def cache_lock(cache, name):
    private_dir(cache)
    try:
        fd = open_owned(cache / f"{name}.lock", os.O_RDWR | os.O_CREAT)
    except OSError as exc:
        raise Skip(f"{cache / (name + '.lock')} cannot be used as a lock file ({exc}). "
                   "Remove it or choose another --cache-dir") from exc
    try:
        os.fchmod(fd, 0o600)
        fcntl.flock(fd, fcntl.LOCK_EX)
        yield
    finally:
        os.close(fd)


def download_progress(name, size, expected):
    total = f" / {expected / MIB:.1f} MiB" if expected else ""
    print(f"Downloading {name} ({size / MIB:.1f} MiB{total})", file=sys.stderr, flush=True)


def resume_download(pin, part):
    # A pre-planted symlink or foreign file is refused before anything is
    # truncated, appended to or chmod'ed.
    with os.fdopen(open_owned(part, os.O_RDWR | os.O_CREAT), "r+b") as stream:
        offset = os.fstat(stream.fileno()).st_size
        if pin.size is not None and offset == pin.size:
            return
        fetch_into(pin, part, stream, offset)


def fetch_into(pin, part, stream, offset):
    headers = {"Range": f"bytes={offset}-"} if offset else {}
    with urlopen(Request(pin.url, headers=headers), timeout=20) as response:
        if response.status == 206:
            match = re.fullmatch(r"bytes (\d+)-(\d+)/(\d+)", response.headers.get("Content-Range", ""))
            if (not match or int(match[1]) != offset or int(match[2]) != int(match[3]) - 1
                    or (pin.size is not None and int(match[3]) != pin.size)):
                part.unlink(missing_ok=True)
                raise RuntimeError(f"{pin.name}: unexpected HTTP Content-Range")
            total = int(match[3])
        elif response.status == 200:
            offset = 0  # The server ignored Range. Start over.
            total = pin.size
            length = response.headers.get("Content-Length", "")
            if total is None and length.isdecimal():
                total = int(length)
        else:
            raise RuntimeError(f"{pin.name}: unexpected HTTP status {response.status}")
        download_progress(pin.name, offset, total)
        next_update = time.monotonic() + 2
        os.fchmod(stream.fileno(), 0o600)
        stream.truncate(offset)  # 0 when the server ignored Range
        stream.seek(offset)
        while chunk := response.read(MIB):
            stream.write(chunk)
            offset += len(chunk)
            if total is not None and offset > total:
                part.unlink()
                raise RuntimeError(f"{pin.name}: download exceeds expected size")
            if time.monotonic() >= next_update:
                download_progress(pin.name, offset, total)
                next_update = time.monotonic() + 2
        download_progress(pin.name, offset, total)
        if total is not None and offset < total:
            raise HTTPException(f"short download ({offset}/{total} bytes). Partial file kept for retry")


def fetch(key, cache, offline, report_artifact, snapshot=None):
    pin = MANIFEST[key]
    final = cache / pin.name
    part = final.with_name(final.name + ".part")
    with cache_lock(cache, pin.name):
        if not pin.sha256:
            final.unlink(missing_ok=True)
            part.unlink(missing_ok=True)
            raise RuntimeError(f"{pin.name}: no pinned SHA-256. Removed any cached files")
        if not os.path.lexists(final):
            if offline:
                raise Skip(f"missing {pin.name}. Fetch {pin.url} and place it in {cache}")
            if pin.size is not None and part.exists() and part.stat().st_size > pin.size:
                part.unlink()
            try:
                resume_download(pin, part)
            except (OSError, HTTPException) as exc:
                raise Skip(f"could not download {pin.name} from {pin.url}: {exc}") from exc
        candidate = final if os.path.lexists(final) else part
        size, computed = read_owned(candidate, snapshot, pin.size)
        verified = computed == pin.sha256 and (pin.size is None or size == pin.size)
        record = {"name": pin.name, "size": size, "sha256": computed, "verified": verified}
        report_artifact(key, record)
        if not verified:
            candidate.unlink()
            raise RuntimeError(f"{pin.name}: size or SHA-256 mismatch (got {size} bytes, {computed}). "
                               "Removed the file")
        if candidate == part:
            part.replace(final)
    return final, record


def archive_filter(member, directory):
    root = Path(directory).resolve()
    name = PurePosixPath(member.name)
    if name.is_absolute() or ".." in name.parts or not (
            member.isfile() or member.isdir() or member.issym() or member.islnk()):
        raise ValueError(f"unsafe archive member {member.name}")
    target = root / name
    if not target.resolve().is_relative_to(root):
        raise ValueError(f"archive member escapes cache directory: {member.name}")
    if member.issym() or member.islnk():
        link = PurePosixPath(member.linkname)
        base = target.parent if member.issym() else root
        resolved = (base / link).resolve()
        if link.is_absolute() or not resolved.is_relative_to(root):
            raise ValueError(f"unsafe archive link {member.name} -> {link}")
        # Only allow hard links to a regular file already extracted. Tarfile
        # can otherwise resolve an unseen link by extracting its target.
        if member.islnk() and (not resolved.is_file() or (base / link).is_symlink()):
            raise ValueError(f"unsafe or forward archive hard link {member.name}")
    if hasattr(tarfile, "data_filter"):
        return tarfile.data_filter(member, directory)
    member.mode &= 0o755
    return member


def extract(path, directory):
    with tarfile.open(path, "r:gz") as archive:
        filtered = hasattr(tarfile, "data_filter")
        for member in archive:
            safe = archive_filter(member, directory)
            if filtered:
                # It has already passed the stdlib data filter above.
                archive.extract(safe, directory, filter="fully_trusted")
            else:
                archive.extract(safe, directory, set_attrs=False)
                if safe.isfile():
                    (directory / safe.name).chmod(safe.mode)


def executable(*paths):
    return next((path for path in paths if path.is_file() and os.access(path, os.X_OK)), None)


def runtime_in(directory, tag, origin):
    bench = executable(directory / "llama-bench")
    completion = executable(directory / "llama-completion", directory / "llama-cli")
    if bench and completion:
        return Runtime(bench, completion, (directory,), tag, origin)
    return None


def local_runtime(options):
    if not options["llama_bin"]:
        return None
    runtime = runtime_in(Path(options["llama_bin"]), "external", "local")
    if not runtime:
        raise Skip("--llama-bin must contain executable llama-bench and llama-completion or llama-cli")
    return runtime


def cached_archive(key, cache, offline, report_artifact, staging_root):
    archive, info = fetch(key, cache, offline, report_artifact)
    dest = cache / f"{archive.name}-{info['sha256']}"
    with cache_lock(cache, dest.name):
        if not (os.path.lexists(dest) and reusable_tree(dest)):
            with tempfile.TemporaryDirectory(dir=staging_root) as staging:
                # Extract a private copy of the bytes hashed here, not the
                # cache entry, which could change after it was verified.
                snapshot = Path(staging) / "archive"
                with open(snapshot, "xb") as copy:
                    size, computed = read_owned(archive, copy)
                if computed != info["sha256"] or size != info["size"]:
                    raise RuntimeError(f"{archive.name} changed after it was verified "
                                       f"(now {size} bytes, {computed}). Run again")
                tree = Path(staging) / "tree"
                tree.mkdir(mode=0o700)
                extract(snapshot, tree)
                secure_tree(tree)
                tree.replace(dest)
    return dest, info


def release_runtime(backend, options, report_artifact):
    if platform.machine() != "x86_64":
        raise Skip("the pinned binaries are Linux x86-64. Supply a local build with --llama-bin")
    cache, offline = Path(options["cache_dir"]), options["offline"]
    staging = options["staging_dir"]
    tree, _ = cached_archive(backend, cache, offline, report_artifact, staging)
    for path in sorted(tree.rglob("llama-bench")):
        runtime = runtime_in(path.parent, TAG, "release")
        if runtime:
            break
    else:
        raise RuntimeError(f"{TAG} archive is missing llama-bench or a completion binary")
    roots = [tree]
    if backend == "cuda":
        runtime_tree, _ = cached_archive("cudart", cache, offline, report_artifact, staging)
        roots.append(runtime_tree)
    libraries = tuple(sorted({path.parent for root in roots for path in root.rglob("*.so*")
                              if path.is_file()}))
    return Runtime(runtime.bench, runtime.completion, runtime.libraries + libraries, TAG, "release")


def llama_env(runtime, backend, libcuda=None):
    env = {key: value for key, value in os.environ.items() if not key.startswith("LLAMA_ARG_")}
    libraries = [str(path) for path in runtime.libraries]
    if backend == "cuda" and env.get("CUDA_LIB_DIR"):
        libraries.append(env["CUDA_LIB_DIR"])
    libraries.append(env.get("LD_LIBRARY_PATH", ""))
    env["LD_LIBRARY_PATH"] = os.pathsep.join(dict.fromkeys(filter(None, libraries)))
    env["LLAMA_ARG_OFFLINE"] = "1"  # Workloads always receive a local model path.
    if backend == "cuda" and libcuda:
        env["LD_PRELOAD"] = " ".join(filter(None, (libcuda, env.get("LD_PRELOAD"))))
    return env


def build_cuda(device, options, command, report_artifact):
    cc = device["compute_capability"]
    arch = "".join(map(str, cc))
    cache = Path(options["cache_dir"])
    source_hash = MANIFEST["source"].sha256
    if not source_hash:
        raise RuntimeError("cannot build llama.cpp without a pinned source SHA-256")
    dest = cache / f"llama-{TAG}-sm{arch}-{source_hash[:12]}"
    with cache_lock(cache, dest.name):
        runtime = runtime_in(dest / "bin", TAG, "cuda-source")
        if runtime and reusable_tree(dest):
            info = loads((dest / "source.json").read_text())
            report_artifact("source", info)
            return runtime
        root = os.environ.get("CUDA_HOME") or os.environ.get("CUDA_PATH")
        nvcc = shutil.which("nvcc") or (shutil.which(str(Path(root) / "bin/nvcc")) if root else None)
        if not nvcc:
            raise Skip("the pinned CUDA binary has no kernel image for this GPU and nvcc is unavailable. "
                       "Install a CUDA 12.x toolkit, supply --llama-bin, or try --llm-backend vulkan")
        version, _ = command([nvcc, "--version"])
        match = re.search(r"\brelease (\d+)\.", version)
        if not match:
            raise Skip("could not identify the local CUDA toolkit version")
        major = int(match[1])
        if major < 12 or (major >= 13 and tuple(cc) < (7, 5)):
            raise Skip(f"CUDA {major} cannot build the fallback for sm_{arch}. Install a CUDA 12.x toolkit")
        if not shutil.which("cmake") or not (shutil.which("ninja") or shutil.which("make")):
            raise Skip("building llama.cpp requires CMake and Ninja or Make")
        staging_root = options["staging_dir"]
        source, info = cached_archive("source", cache, options["offline"], report_artifact, staging_root)
        source = next((path.parent for path in source.glob("llama.cpp-*/CMakeLists.txt")), None)
        if source is None:
            raise RuntimeError(f"{TAG} source archive is missing CMakeLists.txt")
        print(f"Building llama.cpp {TAG} for sm_{arch}", file=sys.stderr, flush=True)
        with tempfile.TemporaryDirectory(dir=staging_root) as staging:
            build = Path(staging) / "build"
            config = ["cmake", "-S", str(source), "-B", str(build), "-DGGML_CUDA=ON",
                      f"-DCMAKE_CUDA_ARCHITECTURES={arch}", f"-DCMAKE_CUDA_COMPILER={nvcc}",
                      "-DCMAKE_BUILD_TYPE=Release", "-DLLAMA_CURL=OFF", "-DLLAMA_BUILD_TESTS=OFF",
                      "-DLLAMA_BUILD_SERVER=OFF", "-DLLAMA_BUILD_EXAMPLES=OFF"]
            generator = "Ninja" if shutil.which("ninja") else "Unix Makefiles"
            command([*config, "-G", generator])
            command(["cmake", "--build", str(build), "--parallel", "2",
                     "--target", "llama-bench", "llama-completion"])
            if not runtime_in(build / "bin", TAG, "cuda-source"):
                raise RuntimeError("fallback build did not produce the llama.cpp executables")
            (build / "source.json").write_text(json.dumps(info))
            secure_tree(build)
            build.replace(dest)
    return runtime_in(dest / "bin", TAG, "cuda-source")


def parse_llama_bench(payload, reps):
    rows = loads(payload)
    if not isinstance(rows, list):
        raise ValueError("llama-bench JSON must be an array")
    rates = {}
    for row in rows:
        if not isinstance(row, dict) or any(type(row.get(key)) is not int for key in ("n_prompt", "n_gen")):
            raise ValueError("invalid llama-bench row")
        name = RATES.get((row["n_prompt"], row["n_gen"]))
        if name is None:
            continue
        values = row.get("samples_ts")
        if name in rates or not isinstance(values, list) or len(values) != reps:
            raise ValueError(f"expected one llama-bench row with {reps} samples for {name}")
        rates[name] = [number(value, name) for value in values]
    if set(rates) != set(RATES.values()):
        raise ValueError("llama-bench JSON is missing pp512 or tg128")
    return rates


def enough_vram(free, weights):
    needed = weights + VRAM_HEADROOM
    if free < needed:
        raise Skip(f"only {free / MIB:.0f} MiB GPU memory free. Need about {needed / MIB:.0f} MiB "
                   "for the model, KV cache and working buffers")


def choose_device(backend, device, listing, weights):
    if backend == "cuda":
        return f"CUDA{device['ordinal']}"
    candidates = re.findall(r"^\s*(Vulkan\d+): (.+?) \(\d+ MiB, (\d+) MiB free\)", listing, re.M)
    override = os.environ.get("LLAMA_VULKAN_DEVICE")
    if override:
        candidates = [row for row in candidates if row[0] == override]
    else:
        def model(name):
            return name.casefold().removeprefix("nvidia ")

        name = model(device["device_name"])
        exact = [row for row in candidates if model(row[1]) == name]
        candidates = exact or [row for row in candidates if name in row[1].casefold()]
    if len(candidates) != 1:
        raise Skip("no unique Vulkan device matches the selected GPU. Check the driver's Vulkan ICD "
                   "or set LLAMA_VULKAN_DEVICE from llama-completion --list-devices")
    selected, _, free = candidates[0]
    enough_vram(int(free) * MIB, weights)
    return selected


def verify_vulkan_device(log, selected, device):
    # The list-devices output omits IDs. Use the model loader's device log
    # from each process so an ordinal from a separate process is insufficient.
    devices = re.findall(r"\busing device (Vulkan\d+) \([^\r\n]*\) \(([^()\r\n]+)\) - \d+ MiB free",
                         log)
    expected = (device.get("pci_bdf") or "").lower()
    if (not re.fullmatch(r"[0-9a-f]{4,8}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]", expected)
            or {(name, bdf.lower()) for name, bdf in devices} != {(selected, expected)}):
        raise Skip(f"could not verify that {selected} used the selected CUDA GPU's PCI address")


def comma_free(model, staging):
    """Return a model path that llama-bench's comma-separated -m accepts.

    Paths with a comma get aliases in a worker-owned directory. All shards
    stay together there, with the same name changed in every shard.
    """
    shards = model_shards(model)
    if not any("," in str(path) for path in shards):
        return model
    if staging is None or "," in str(staging):
        raise Skip("llama-bench cannot load a model path containing a comma. Move the model, "
                   "or use a --cache-dir without commas")
    alias = Path(tempfile.mkdtemp(prefix="model-", dir=staging))
    for shard in shards:
        (alias / shard.name.replace(",", "_")).symlink_to(shard.absolute())
    return alias / model.name.replace(",", "_")


def measure(runtime, backend, device, model, weights, options, command, emit):
    env = llama_env(runtime, backend, options.get("libcuda"))
    listing = ""
    if backend == "vulkan":
        output, log = command([runtime.completion, "--list-devices"], env=env, gpu=True)
        listing = output + "\n" + log
    selected = choose_device(backend, device, listing, weights)
    version, version_log = command([runtime.bench, "--version"], env=env, gpu=True)
    version_text = (version or version_log).strip()
    build = re.search(r"\bversion:\s*b?(\d+)", version_text, re.I)
    tag = f"b{build[1]}" if runtime.origin == "local" and build else runtime.tag
    emit({"runtime": {"tag": tag, "origin": runtime.origin, "device": selected,
                      "version": version_text[-500:]}})
    common = ["-m", str(comma_free(model, options.get("staging_dir"))), "-ngl", "99", "--device", selected]
    started = time.monotonic()
    warmed = True
    try:
        for shard in model_shards(model):
            for _ in file_chunks(shard):
                pass
    except OSError:
        warmed = False
    emit({"page_cache_warmup_done": warmed, "page_cache_warmup_s": time.monotonic() - started})
    output, log = command([runtime.bench, *common, "-p", "512", "-n", "128",
                           "-r", str(options["repetitions"]), "-o", "json", "--verbose"],
                          env=env, gpu=True)
    if backend == "vulkan":
        verify_vulkan_device(log, selected, device)
    if not _has_model_offload(log, re.escape(selected)):
        raise Skip(f"llama-bench reported no model offload to {selected}")
    rates = parse_llama_bench(output, options["repetitions"])
    for name, values in rates.items():
        for value in values:
            emit({"sample": [name, value]})
    bench_log = log
    # Recent llama-cli has a single-turn mode and can save the generated text
    # separately from its terminal UI. Older builds use the completion flags.
    mode = ["-no-cnv"]
    with tempfile.TemporaryDirectory(dir=options.get("staging_dir")) as directory:
        output_file = Path(directory) / "completion.txt"
        if runtime.completion.name != "llama-completion":
            help_text, help_log = command([runtime.completion, "--help"], env=env, gpu=True)
            help_text += help_log
            if "--no-conversation" not in help_text:
                mode = ["--single-turn"]
            if "--output-file" in help_text:
                mode.extend(("--output-file", str(output_file)))
        output, log = command([runtime.completion, *common, "-p", PROMPT, "-c", "512", "-n", "128",
                               "--temp", "0", "--seed", "42", *mode, "--no-display-prompt",
                               "--simple-io", "--verbosity", "4", "--perf", "--fit", "off"],
                              env=env, gpu=True)
        if "--output-file" in mode:
            if not output_file.is_file():
                raise RuntimeError("llama-cli did not write its output file")
            transcript = output_file.read_text(encoding="utf-8")
            # llama-cli records the input turn before the assistant's response.
            response = transcript.removeprefix(f"User:\n{PROMPT}\n\n")
            if not response.startswith("Assistant:\n"):
                raise RuntimeError("llama-cli output file has no assistant turn")
            output = response.removeprefix("Assistant:\n")
        else:
            # The stdout marker is followed by two final newlines.
            output = output.removesuffix(" [end of text]\n\n\n")
    if backend == "vulkan":
        verify_vulkan_device(log, selected, device)
    if output.strip() in ("", "[end of text]"):
        raise RuntimeError(f"{runtime.completion.name} produced no greedy output")
    if not _has_model_offload(log, re.escape(selected)):
        raise RuntimeError(f"{runtime.completion.name} produced no model offload evidence for {selected}")
    emit({"output_sha256": greedy_output_digest(output)})
    if load := LOAD_MS.search(log) or LOAD_MS.search(bench_log):
        if float(load[1]) > 0:
            emit({"sample": ["load_ms", float(load[1])]})
    if backend == "cuda":
        for gpu, mib in CUDA_WEIGHTS.findall(log + "\n" + bench_log):
            if gpu == selected and float(mib) > 0:
                emit({"sample": ["cuda_model_mib", float(mib)]})
                break


def run_llm(backend, device, options, command, emit):
    cache, offline = Path(options["cache_dir"]), options["offline"]

    def report_artifact(key, record):
        emit({"artifact": [key, record]})

    if backend == "vulkan":
        try:
            ctypes.CDLL("libvulkan.so.1")
        except OSError as exc:
            raise Skip("Vulkan loader libvulkan.so.1 is missing. Install it and the driver's Vulkan ICD") from exc
    model_path = options["llm_model"] or os.environ.get("LLAMA_MODEL")
    pin = MANIFEST["model"]
    emit({"backend": backend, "compute_capability": device["compute_capability"]})
    if model_path:
        shards = model_shards(Path(model_path).resolve())
        if not all(path.is_file() for path in shards):
            raise Skip("local GGUF model or one of its shards is missing")
        weights = sum(path.stat().st_size for path in shards)
    else:
        weights = pin.size
    if backend == "cuda":
        enough_vram(device["free_bytes"], weights)
    runtime = local_runtime(options)
    if offline:
        keys = [] if model_path else ["model"]
        if not runtime:
            keys.extend(("cuda", "cudart") if backend == "cuda" else ("vulkan",))
        missing = [MANIFEST[key] for key in keys if not (cache / MANIFEST[key].name).is_file()]
        if missing:
            links = ", ".join(f"{pin.name} from {pin.url}" for pin in missing)
            raise Skip(f"fetch {links} and place the files in {cache}")
    if runtime:
        for key, path in (("llama-bench", runtime.bench), ("completion", runtime.completion)):
            report_artifact(key, {"name": path.name, "size": path.stat().st_size,
                                  "sha256": sha256(path), "verified": False})
    else:
        runtime = release_runtime(backend, options, report_artifact)
    # Both llama.cpp programs and the optional CUDA retry reopen the model by name.
    with tempfile.TemporaryDirectory(dir=options.get("staging_dir")) as directory:
        if model_path:
            copies = [shutil.copyfile(path, Path(directory) / path.name) for path in shards]
            if sum(path.stat().st_size for path in copies) != weights:
                raise Skip("local model size changed during staging")
            identities = [{"name": path.name, "sha256": sha256(path)} for path in copies]
            verified = len(copies) == 1 and identities[0]["sha256"] == pin.sha256 and weights == pin.size
            digest = identities[0]["sha256"] if len(copies) == 1 else greedy_output_digest(
                "\n".join(row["sha256"] for row in identities))
            model, record = copies[0], {"name": copies[0].name, "size": weights, "sha256": digest,
                                       "verified": verified, "shards": identities}
            report_artifact("model", record)
        else:
            model = Path(directory) / pin.name
            with model.open("xb") as snapshot:
                _, record = fetch("model", cache, offline, report_artifact, snapshot)
        emit({"model": record})
        measure_with_fallback(runtime, backend, device, model, weights, options, command, emit, report_artifact)


def measure_with_fallback(runtime, backend, device, model, weights, options, command, emit, report_artifact):
    try:
        measure(runtime, backend, device, model, weights, options, command, emit)
    except NoCudaKernel as exc:
        if backend != "cuda" or runtime.origin != "release":
            raise Skip("this llama.cpp binary has no kernel image for the selected GPU") from exc
        if not options.get("allow_source_build"):
            raise Skip("the pinned CUDA binary has no kernel image for this GPU. Run again with "
                       "--allow-source-build to compile the pinned llama.cpp source here (needs nvcc, "
                       "CMake and several more minutes), or use --llama-bin or --llm-backend vulkan") from exc
        emit({"reset_samples": True})
        runtime = build_cuda(device, options, command, report_artifact)
        try:
            measure(runtime, backend, device, model, weights, options, command, emit)
        except NoCudaKernel as retry:
            raise Skip("the local CUDA build also reported no kernel image for the selected GPU") from retry
