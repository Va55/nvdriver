#!/usr/bin/env python3
"""Read-only R580 engine class and copy-engine capability comparison on TU102 or AD102.

Run after the validation and health checks in AGENTS.md on a dedicated single-GPU
guest. Use an external foreground timeout for EACH capture. Stop on a timeout or
error. Never retry a stuck open (a timeout cannot recover a task in state D).

    timeout -k 10 60 python3 tools/probe_engine_caps.py --capture > reference.json

Repeat on the same board with the other driver into trial.json. Check both exit
codes before comparing with "diff -u reference.json trial.json". Exit 0 means
the capture completed. Inspect RM status values, class order, aggregate versus
individual CE words and the last two bytes of each CE response (seeded a55a).
A refused alias or changed CE padding is recorded as data. For each COPY0..4
advertised by both inventories, pce.routes records the physical engine mask
and the other COPY IDs whose masks overlap it. shared_mismatch compares that
overlap with SHARED in the aggregate capability word. Missing, zero or refused
masks make pce.complete false. In that case shared_mismatch is null unless
overlap was observed. A mask on a refused call is only the returned field.
Inspect the routes even if the flags agree, since the actual partners can
differ. Malformed replies, unexpected errors or class-list sentinel changes
abort the capture.

Requires probe_fb_stats.py alongside this file. Only the active 580.178.04 ABI is
accepted. The JSON omits PCI addresses, pointers and driver-specific identifiers.
"""
import argparse
import ctypes
from functools import partial
import json
import struct
import sys

import probe_fb_stats as rm


GET_ENGINES_V2 = 0x20800170
GET_ENGINE_CLASSLIST = 0x20800124
CE_GET_ALL_CAPS = 0x20802A0A
CE_GET_CAPS_V2 = 0x20802A03
CE_GET_CE_PCE_MASK = 0x20802A02
PCE_PARAMS = struct.Struct("<II")
COPY0 = 9
COPY_COUNT = 10  # NV2080_ENGINE_TYPE_COPY_SIZE
PROBE_COPIES = 5  # Bound both read-only queries to COPY0..4 on TU102/AD102.
CE_SHARED = 1 << 1  # Cap byte 0, as in uvm/interface_dispatch.rs.
CLASS_PARAMS = struct.Struct("<IIQ")
MARKER = 0xA5A5A5A5


def engine_classes(control, engine):
    # Count first. Never trust a returned pointer, even for a successful request.
    request = CLASS_PARAMS.pack(engine, 0, 0)
    status, raw = control(GET_ENGINE_CLASSLIST, len(request), request)
    echoed, count, pointer = CLASS_PARAMS.unpack(raw)
    if echoed != engine or pointer:
        raise RuntimeError(f"engine {engine}: changed count request header")
    row = {"engine": engine, "status": status, "count": count}
    if status in (0x1F, 0x3D, 0x56):
        return row
    if status or not 1 <= count <= 64:
        raise RuntimeError(f"engine {engine}: class count {count}, status {status:#x}")

    capacity = count + 2
    words = (ctypes.c_uint32 * capacity)(*([MARKER] * capacity))
    address = ctypes.addressof(words)
    request = CLASS_PARAMS.pack(engine, capacity, address)
    status, raw = control(GET_ENGINE_CLASSLIST, len(request), request)
    if status or CLASS_PARAMS.unpack(raw) != (engine, count, address):
        raise RuntimeError(f"engine {engine}: inconsistent class-list reply, status {status:#x}")
    if words[count:] != [MARKER, MARKER] or MARKER in words[:count]:
        raise RuntimeError(f"engine {engine}: class-list sentinel mismatch")
    row.update(capacity=capacity, classes=[hex(word) for word in words[:count]],
               pointer_preserved=True, tail_untouched=True)
    return row


def ce_reply(control, cmd, request, label):
    status, raw = control(cmd, len(request), request)
    if status not in (0, 0x56) or len(raw) != len(request) or raw[:4] != request[:4]:
        raise RuntimeError(f"{label}: invalid reply, status {status:#x}")
    return status, raw


def pce_routes(control, copies, aggregate, inventories_complete):
    # The entire eight-byte block is ceEngineType and pceMask. No padding.
    routes = []
    masks = {}
    for engine in copies:
        request = PCE_PARAMS.pack(engine, 0)
        status, raw = ce_reply(control, CE_GET_CE_PCE_MASK, request, f"PCE mask for CE {engine}")
        _, mask = PCE_PARAMS.unpack(raw)
        shared = bool(aggregate[2 * (engine - COPY0)] & CE_SHARED)
        routes.append({"engine": engine, "status": status, "mask": hex(mask), "shared": shared})
        if not status and mask:
            masks[engine] = mask

    complete = inventories_complete and len(masks) == len(copies)
    for row in routes:
        engine = row["engine"]
        mask = masks.get(engine, 0)
        peers = [other for other, bits in masks.items() if other != engine and bits & mask]
        row["overlaps"] = peers
        # A positive intersection is conclusive even with missing peers.
        row["shared_mismatch"] = (bool(peers) != row["shared"]) if complete or peers else None
    return {"complete": complete, "routes": routes}


def read_engine_caps(control):
    status, raw = control(GET_ENGINES_V2, 340)
    if status or len(raw) != 340:
        raise RuntimeError(f"engine enumeration failed, status {status:#x}")
    count, *slots = struct.unpack("<85I", raw)
    # R580 has room for 84 IDs. Bound the probe to the measured TU102/AD102 scope.
    engines = slots[:count]
    if not 1 <= count <= 16 or len(set(engines)) != count or 1 not in engines or any(
        engine in (0, 0xFFFFFFFF) for engine in engines
    ):
        raise RuntimeError(f"invalid engine inventory (count {count})")
    classes = [engine_classes(control, engine) for engine in engines]

    status, aggregate = control(CE_GET_ALL_CAPS, 136)
    if status or len(aggregate) != 136:
        raise RuntimeError(f"CE_GET_ALL_CAPS failed, status {status:#x}")
    mask = struct.unpack_from("<Q", aggregate, 128)[0]
    if COPY0 not in engines or not mask & 1:
        raise RuntimeError("missing CE0 in engine list or present mask")
    advertised = [engine for engine in engines if COPY0 <= engine < COPY0 + COPY_COUNT]
    copies = [engine for engine in advertised
              if engine < COPY0 + PROBE_COPIES and mask & (1 << (engine - COPY0))]
    advertised_mask = sum(1 << (engine - COPY0) for engine in advertised)
    complete = len(copies) == len(advertised) and mask == advertised_mask
    aggregate_words = [aggregate[2 * i:2 * i + 2].hex() for i in range(COPY_COUNT)]
    queries = []
    for engine in copies:
        index = engine - COPY0
        word = aggregate_words[index]
        for kind in (engine, 0x40 + index):
            request = struct.pack("<IH2s", kind, 0, b"\xa5\x5a")
            status, raw = ce_reply(control, CE_GET_CAPS_V2, request, f"CE {kind}")
            queries.append({"index": index, "engine": kind, "alias": kind != engine,
                            "aggregate": word, "status": status, "response": raw[4:].hex()})
    return {"engines": engines, "classes": classes, "present": hex(mask),
            "aggregate_words": aggregate_words, "ce": queries, "pce": pce_routes(control, copies, aggregate, complete)}


def engine_queries(ctl, client, sub, out):
    out["measurement"] = read_engine_caps(partial(rm.control, ctl, client, sub))
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter,
                                     allow_abbrev=False)
    parser.add_argument("--capture", required=True, action="store_true", help="open the sole GPU under timeout")
    parser.parse_args(argv)
    out = {}
    try:
        if rm.run_subdevice_probe(None, out, engine_queries, required_version=b"580.178.04"):
            raise RuntimeError(out["error"])
    except (OSError, RuntimeError, struct.error) as error:
        print(f"probe_engine_caps: {error}", file=sys.stderr)
        return 1
    print(json.dumps({"rm_api_version": out["rm_api_version"], **out["measurement"]}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
