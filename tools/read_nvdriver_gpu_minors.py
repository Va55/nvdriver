"""Resolve live nvdriver bindings and GPU nodes to instance records."""

import fcntl
from pathlib import Path
import struct
import sys

CARD_INFO_SIZE = 72
MAX_GPUS = 32
CARD_INFO = 0xC00046C8 | ((CARD_INFO_SIZE * MAX_GPUS) << 16)
DRIVER = Path("/sys/bus/pci/drivers/nvidia_rs")
# The second one until the nodes got a major number of their own: an older module may still be loaded.
NODE_CLASSES = (Path("/sys/class/nvidia-rs-compat"), Path("/sys/class/misc"))
GPU_NODE_PREFIX = "nvidia-rs-rmapi-gpu"


def identity(path):
    entry = path.stat()
    return (entry.st_dev, entry.st_ino)


def legacy_minors():
    cards = bytearray(CARD_INFO_SIZE * MAX_GPUS)
    with open("/dev/nvidia-rs-rmapi-ctl", "rb", buffering=0) as control:
        fcntl.ioctl(control, CARD_INFO, cards)

    for offset in range(0, len(cards), CARD_INFO_SIZE):
        valid, domain, bus, slot = struct.unpack_from("<B3xIBB", cards, offset)
        if valid:
            minor, = struct.unpack_from("<I", cards, offset + 56)
            yield f"{domain:04x}:{bus:02x}:{slot:02x}", minor


def binding_records():
    bindings = {entry.name: identity(entry) for entry in DRIVER.glob("????:*:*.*")}
    by_identity = {instance: bdf for bdf, instance in bindings.items()}
    records = {}
    used_minors = {}
    legacy_nodes = {}
    for node in (node for cls in NODE_CLASSES for node in cls.glob(f"{GPU_NODE_PREFIX}[0-9]*")):
        minor = int(node.name[len(GPU_NODE_PREFIX):])
        node_id = identity(node)
        parent = node / "device"
        if parent.is_symlink():
            bdf = by_identity.get(identity(parent))
            if bdf is not None:
                if bdf in records:
                    raise ValueError(f"conflicting GPU nodes for {bdf}: {records[bdf][1].name} and {node.name}")
                if minor in used_minors and used_minors[minor] != bdf:
                    raise ValueError(f"conflicting BDFs for GPU minor {minor}: {used_minors[minor]} and {bdf}")
                records[bdf] = (minor, node, node_id, "pci")
                used_minors[minor] = bdf
        else:
            if minor in legacy_nodes:
                raise ValueError(f"duplicate legacy GPU node minor {minor}")
            legacy_nodes[minor] = (node, node_id)

    if legacy_nodes:
        slots = {}
        for bdf in bindings:
            slots.setdefault(bdf.rsplit(".", 1)[0], []).append(bdf)
        for slot, minor in legacy_minors():
            matching = slots.get(slot, [])
            if len(matching) == 1 and minor in legacy_nodes:
                bdf = matching[0]
                if bdf in records and (records[bdf][0] != minor or records[bdf][3] != "legacy"):
                    raise ValueError(f"conflicting GPU nodes for {bdf}: minor {records[bdf][0]} and {minor}")
                if minor in used_minors and used_minors[minor] != bdf:
                    raise ValueError(f"conflicting BDFs for GPU minor {minor}: {used_minors[minor]} and {bdf}")
                records[bdf] = (minor, *legacy_nodes[minor], "legacy")
                used_minors[minor] = bdf

    for bdf, (minor, node, node_id, method) in records.items():
        pci_id = bindings[bdf]
        parent_current = identity(node / "device") == pci_id if method == "pci" else not (node / "device").is_symlink()
        if identity(DRIVER / bdf) != pci_id or identity(node) != node_id or not parent_current:
            raise OSError(f"binding for {bdf} changed while resolving its GPU node")
        yield bdf, "%d:%d" % pci_id, minor, "%d:%d" % node_id, method


def main():
    try:
        records = list(binding_records())
    except (OSError, ValueError) as error:
        sys.exit(f"ABORT: could not resolve nvdriver GPU bindings: {error}")
    for record in records:
        print(*record)


if __name__ == "__main__":
    main()
