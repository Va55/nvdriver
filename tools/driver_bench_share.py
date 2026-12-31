# SPDX-License-Identifier: MIT
"""Allowlisted projection of private driver benchmark captures for sharing."""

from datetime import datetime, timezone
import hashlib
import json
from pathlib import PurePosixPath
import re

ARCHITECTURES = {
    5: "maxwell", 6: "pascal", 7: "volta", 8: "ampere", 9: "hopper",
    10: "blackwell", 11: "blackwell", 12: "blackwell",
    (7, 5): "turing", (8, 9): "ada",
}
MODULES = ("nvidia", "nvidia_rs")
ARTIFACTS = {"model", "llama-bench", "completion", "cuda", "vulkan", "cudart", "source"}
SENSITIVE_KEYS = {
    "uuid", "gpu_uuid", "serial", "serial_number", "gpu_serial", "hostname",
    "host_name", "host", "username", "user_name", "user", "login", "nodename",
    "machine_name", "pc_name", "service_tag",
}
ADDRESS = re.compile(
    r"\b(?:GPU-|MIG-)?[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b"
    r"|\b(?:GPU-|MIG-)[0-9a-f]{32}\b"
    r"|\b(?:[0-9a-f]{4,8}:)?[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]\b"
    r"|\b[0-9a-f]{2}(?:[:-][0-9a-f]{2}){5}\b"
    r"|\b[0-9a-f]{4}(?:\.[0-9a-f]{4}){2}\b"
    r"|\b(?:\d{1,3}\.){3}\d{1,3}\b"
    r"|[0-9a-f]*:[0-9a-f:]*:[0-9a-f:]+"  # IPv6
    r"|(?<!\w)::(?!\w)", re.IGNORECASE)


def match(value, pattern):
    return value if isinstance(value, str) and re.fullmatch(pattern, value) else None


def digest(value):
    return match(value, r"[0-9a-fA-F]{64}")


def capability(value):
    return value if (isinstance(value, list) and len(value) == 2 and
                     all(type(part) is int and 0 <= part <= 99 for part in value)) else None


def architecture(driver):
    reported = driver.get("architecture")
    if reported in ARCHITECTURES.values():
        return reported
    cc = capability(driver.get("compute_capability"))
    return ARCHITECTURES.get(tuple(cc), ARCHITECTURES.get(cc[0], "unknown")) if cc else "unknown"


def identifiers(obj):
    if isinstance(obj, dict):
        for key, value in obj.items():
            key = re.sub(r"(?<=[a-z])(?=[A-Z])", "_", key).lower().replace("-", "_")
            if key in SENSITIVE_KEYS and isinstance(value, (str, int)) and str(value):
                yield str(value)
            yield from identifiers(value)
    elif isinstance(obj, list):
        for value in obj:
            yield from identifiers(value)


def public_label(value, secrets):
    if not isinstance(value, str):
        return None
    value = re.split(r"\b(?:GPU UUID|serial(?: number)?|host(?:name| name)|user(?:name| name))"
                     r"\s*[:=]", value, maxsplit=1, flags=re.I)[0]
    value = ADDRESS.sub("", value)
    for secret in secrets:
        value = re.sub(r"(?<!\w)" + re.escape(secret) + r"(?!\w)", "", value, flags=re.I)
    value = " ".join(value.split())
    # Product names use plain text. Drop paths, URLs, markup,
    # shell fragments and identifiers embedded in unsupported label formats.
    return match(value, r"[\w .()+®™-]{1,120}")


# An IPv4 address inside a build suffix, with the separator before it. Word
# boundaries do not work here because "_" counts as a word character.
SUFFIX_IPV4 = re.compile(r"[-.+~_]?(?<!\d)(?:\d{1,3}\.){3}\d{1,3}(?!\d)")


def version(value):
    # Keep dotted versions and build suffixes, but drop any address-like text.
    value = match(value, r"\d[\w.+~-]{0,79}")
    if value and (ADDRESS.search(value) or SUFFIX_IPV4.search(value)):
        # The leading release has up to four numeric parts (6.6.87.2-microsoft-...)
        # and is kept. Only the suffix after it is scrubbed.
        lead = re.match(r"(\d+(?:\.\d+){0,3})([-+~_].*)", value)
        if lead:
            value = lead[1] + ADDRESS.sub("", SUFFIX_IPV4.sub("", lead[2]))
        else:
            value = ADDRESS.sub("", value)
        value = match(value.rstrip("-.+~_"), r"\d[\w.+~-]{0,79}")
    return value


# Parts of a kernel release suffix that distributions and kernel builds use.
# Anything else, such as a CONFIG_LOCALVERSION naming the machine, is replaced.
KERNEL_SUFFIX_PART = re.compile(
    r"\d+|rc\d+|g[0-9a-f]{7,40}|dirty|generic|lowlatency|virtual|aws|azure|gcp|gke|oracle|kvm|ibm"
    r"|nvidia|raspi|realtime|rt\d*|amd64|arm64|armmp|lpae|i686|x86_64|aarch64|ppc64le|s390x|cloud"
    r"|microsoft|standard|wsl2|pve|lts|zen\d*|hardened\d*|arch\d*|fc\d+|el\d+(?:_\d+)?|amzn\d+"
    r"|oe\d+|default|deb\d+u?|bpo|gentoo|dist|manjaro|xanmod\d*|x64v\d|cachyos|rpt|rpi\d*|v[678]l?"
    r"|2712|liquorix|lqx\d*|debug|desktop|server|mainline|tegra|pae|current|edge|virt|smp|asahi",
    re.I)
KERNEL_PLACEHOLDER = "redacted"


def kernel_release(value):
    """The numeric kernel release and its known distribution flavour parts.

    A release string can end in a local version that names the machine
    (6.12.0-myhost). Unrecognized suffix parts become "redacted", so the
    report shows that something was removed.
    """
    value = version(value)
    lead = re.match(r"(\d+(?:\.\d+){0,3})(.*)", value) if value else None
    if not lead:
        return value
    parts = re.split(r"([-.+~])", lead[2])
    for index in range(0, len(parts), 2):
        if parts[index] and not KERNEL_SUFFIX_PART.fullmatch(parts[index]):
            parts[index] = KERNEL_PLACEHOLDER
    suffix = re.sub(rf"{KERNEL_PLACEHOLDER}(?:[-.+~]{KERNEL_PLACEHOLDER})+", KERNEL_PLACEHOLDER, "".join(parts))
    # Keep the placeholder apart from the numeric release (6.12.0myhost).
    return lead[1] + ("-" if suffix.startswith(KERNEL_PLACEHOLDER) else "") + suffix


def identity(driver, secrets):
    cleaned = {"device_name": public_label(driver.get("device_name"), secrets)}
    # os-release NAME can identify a private image even when it contains only plain words.
    cleaned["distro"] = match(driver.get("distro"), r"Ubuntu|Debian GNU/Linux|Fedora Linux|Arch Linux|"
                              r"Linux Mint|Pop!_OS|NixOS|Gentoo|Alpine Linux|openSUSE (?:Leap|Tumbleweed)|"
                              r"Red Hat Enterprise Linux|Rocky Linux|AlmaLinux|CentOS Stream|Nobara Linux")
    cleaned.update({key: (kernel_release if key == "kernel" else version)(driver.get(key))
                    for key in ("kernel", "nvrm_version", "module_version")})
    cleaned["distro_version"] = match(driver.get("distro_version"), r"[0-9]{1,4}(?:\.[0-9]{1,4}){0,2}")
    for key in ("kernel", "module_version", "distro", "distro_version"):
        if cleaned[key] and any(re.search(r"(?<!\w)" + re.escape(secret) + r"(?!\w)",
                                          cleaned[key], re.I) for secret in secrets):
            cleaned[key] = None
    if not cleaned["kernel"]:
        cleaned["kernel"] = "unknown"
    cleaned.update(module=driver["module"],
                   cuda_driver_api=driver["cuda_driver_api"],
                   compute_capability=capability(driver.get("compute_capability")),
                   pci_device_id=match(driver.get("pci_device_id"), r"[0-9a-fA-F]{4}:[0-9a-fA-F]{4}"),
                   vram_bytes=driver.get("vram_bytes") if type(driver.get("vram_bytes")) is int else None,
                   persistence_mode=match(driver.get("persistence_mode"), r"enabled|disabled|unknown") or "unknown",
                   gpu_state=match(driver.get("gpu_state"), r"cold|initialized|unknown") or "unknown",
                   nvidia_persistenced=driver.get("nvidia_persistenced")
                   if type(driver.get("nvidia_persistenced")) is bool else None)
    cleaned["architecture"] = architecture({**cleaned, "architecture": driver.get("architecture")})
    if "hmm_migration" in driver:
        cleaned["hmm_migration"] = match(driver["hmm_migration"], r"enabled|disabled|unknown") or "unknown"
    return cleaned


def artifact(source):
    if not isinstance(source, dict):
        return {}
    clean = {"sha256": digest(source.get("sha256"))}
    for key, kind in (("size", int), ("verified", bool)):
        if type(source.get(key)) is kind:
            clean[key] = source[key]
    return clean


def inference(data):
    cleaned = {}
    for backend in ("cuda", "vulkan"):
        if not isinstance(data.get(backend), dict):
            continue
        source = data[backend]
        runtime = source.get("runtime", {})
        version = runtime.get("version")
        # Keep the llama.cpp build and commit from --version. Its remaining
        # output can contain the compiler, target and a local working path.
        build = re.search(r"\bversion:\s*(b?\d+)(?:\s*\(([0-9a-f]{7,40})\))?",
                          version, re.I) if isinstance(version, str) else None
        cleaned[backend] = {
            "output_sha256": digest(source.get("output_sha256")),
            "compute_capability": capability(source.get("compute_capability")),
            "model": artifact(source.get("model")),
            "artifacts": {key: artifact(value) for key, value in source.get("artifacts", {}).items()
                          if key in ARTIFACTS},
            "runtime": {"tag": match(runtime.get("tag"), r"b\d+|external"),
                        "origin": match(runtime.get("origin"), r"local|release|cuda-source"),
                        "version": " ".join(part for part in build.groups() if part) if build else None},
        }
        for key in ("page_cache_warmup_done", "page_cache_warmed"):
            if type(source.get(key)) is bool:
                cleaned[backend][key] = source[key]
        seconds = source.get("page_cache_warmup_s")
        if type(seconds) in (int, float) and 0 <= seconds < float("inf"):
            cleaned[backend]["page_cache_warmup_s"] = seconds
    return cleaned


def scrub(run, cases, names, operations, secrets):
    """Keep known benchmark fields and structured diagnostics without raw logs."""
    codes = {
        "bar1_unsupported", "unsupported", "timeout", "interrupted", "libcuda_unavailable",
        "kernel_health", "blocked_driver_task", "health_check_failed", "no_result",
        "llm_failed", "llm_skipped", "suite_stopped", "opt_in_required", "tool_missing",
        "module_has_holders", "module_in_use", "module_unloaded", "module_identity_unverified", "module_signature_policy",
        "module_not_loaded", "module_build_changed", "module_params_unverified", "module_params_changed", "module_load_blocked", "module_loader_unverified", "cold_tool_target", "cuda_drain_failed", "root_required", "confirmation_required", "module_ambiguous",
        "missing_device_node", "module_unidentified", "module_mismatch", "user_skipped",
        "missing_symbol", "null_pointer", "incorrect_data", "gpu_unavailable",
        "RuntimeError", "EOFError", "ValueError", "unavailable", "prerequisite_failed",
    }

    def clean_error(problem):
        code, source, operation = (problem[key] for key in ("code", "source", "operation"))
        clean = {"code": code if type(code) is int or code in codes else "unavailable",
                 "source": source if source in ("cuda", "probe", "llm", "os", "exit", "cleanup") else "probe",
                 "operation": operation if operation in operations else "details removed"}
        cause = problem.get("cause")
        if isinstance(cause, dict) and (cause.keys() >= {"code", "source", "operation"}):
            clean["cause"] = clean_error(cause)
        if problem.get("driver_state") in ("loaded", "unconfirmed") and problem.get("module") in MODULES:
            clean.update(driver_state=problem["driver_state"], module=problem["module"])
        return clean

    def clean_trial(trial):
        if "error" in trial:
            return {**({"count": trial["count"]} if "count" in trial else {}),
                    "error": clean_error(trial["error"])}
        row = {key: trial[key] for key in ("value", "bytes", "page_bytes") if key in trial}
        if "fallbacks" in trial:
            row["fallbacks"] = [
                {"bytes": item["bytes"], **{key: clean_error(item[key])
                                          for key in ("error", "free_vram_error") if key in item}}
                for item in trial["fallbacks"] if type(item.get("bytes")) is int]
        if "retries" in trial:
            row["retries"] = [clean_error(item) for item in trial["retries"]]
        return row

    settings = run["settings"]
    clean_settings = {"repetitions": settings["repetitions"], "timeout_s": settings["timeout_s"]}
    for key in ("quick", "offline", "module_cycle", "llm", "allow_source_build"):
        if type(settings.get(key)) is bool:
            clean_settings[key] = settings[key]
    if type(settings.get("llm_timeout_s")) in (int, float):
        clean_settings["llm_timeout_s"] = settings["llm_timeout_s"]
    if settings.get("llm_backend") in ("cuda", "vulkan", "both"):
        clean_settings["llm_backend"] = settings["llm_backend"]
    for key in ("only", "skip"):
        if isinstance(settings.get(key), list):
            clean_settings[key] = [case for case in settings[key] if isinstance(case, str) and case in cases]
    tool = run.get("tool", {})
    return {
        "schema": run["schema"], "driver": identity(run["driver"], secrets),
        "tool": {"version": match(tool.get("version"), r"v?\d+(?:\.\d+){0,3}"),
                 "git_commit": match(tool.get("git_commit"), r"[0-9a-fA-F]{7,64}"),
                 "date": match(tool.get("date"), r"[0-9]{8}")},
        "settings": clean_settings, "passed": run["passed"], "interrupted": run.get("interrupted") is True,
        "stop": clean_error(run["stop"]) if run.get("stop") else None,
        "worker_errors": [{**clean_error(issue), **({"case": issue["case"]}
                           if issue.get("case") in cases else {})} for issue in run["worker_errors"]],
        "tests": {case: {"status": info["status"], "seconds": info["seconds"]}
                  for case, info in run.get("tests", {}).items()
                  if case in cases and info.get("status") in ("OK", "SKIP", "PARTIAL")
                  and type(info.get("seconds")) in (int, float)},
        "llm": inference(run.get("llm", {})),
        "metrics": {name: {**entry, "trials": [clean_trial(trial) for trial in entry["trials"]]}
                    for name, entry in run["metrics"].items() if name in names},
    }


def result_path(run, bundle):
    """Suggest a repository path that differs for each distinct scrubbed bundle."""
    driver = run["driver"]
    token = hashlib.sha256(json.dumps(bundle, sort_keys=True, separators=(",", ":")).encode()).hexdigest()[:8]
    slug = re.sub(r"[^a-z0-9]+", "-", (driver.get("device_name") or "unknown-gpu").lower()).strip("-")
    date = run["tool"]["date"] or datetime.now(timezone.utc).strftime("%Y%m%d")
    return PurePosixPath("benchmarks", "results", architecture(driver), f"{slug or 'unknown-gpu'}-{date}-{token}.json")
