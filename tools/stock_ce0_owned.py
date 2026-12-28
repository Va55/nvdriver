#!/usr/bin/env python3
"""Read matching stock CE0 packets from the CUDA probe's existing CPU VMAs."""
import json
import runpy
import struct
import sys
import threading
import time
from functools import partial
from pathlib import Path

from first_pbentry_owned import address, read_owned

CANDIDATES_PER_STAGE = 4
LATE_STAGE = "semaphore_c_end"
MAX_LATE_BYTES = 128
TIME_LIMIT = 8.0
CE_PACKET = (0x20018000, 0xc0b5, 0x20038090, None, None, 1, 0x200180c0, 0x14)
STAGES = {
    (0x20140000, 0x20018000): ("set_object", 8),
    (0x20140240, 0x20038090): ("semaphore_a", 16),
    (0x20140248, 0x20038090): (LATE_STAGE, None),
}
MAX_CANDIDATES = CANDIDATES_PER_STAGE * len(STAGES)


def stage(state):
    if state["target"] != 6:
        return None
    # FIRST/FINAL are hardware bookkeeping. Retain the raw header in the
    # capture, but match the type, level, subchannel and method here.
    header = state["pb_header"] & 0xe0173ffc
    return STAGES.get((header, state["hdr_shadow"]))


def decode_segment(words):
    """Walk Pascal DMA headers and operands without resynchronizing on errors."""
    packets = []
    groups = []
    result = {"packets": packets, "semaphore_groups": groups}
    cursor = 0
    while cursor < len(words):
        header = words[cursor]
        opcode = header >> 29
        tertiary = (header >> 16) & 3
        packet = {"offset": cursor * 4, "header": hex(header)}
        if header == 0:
            packet["kind"] = "nop"
            count = 0
        elif opcode == 0 and tertiary != 0:
            packet.update(kind=("set_subdevice_mask", "store_subdevice_mask",
                                "use_subdevice_mask")[tertiary - 1],
                          mask=hex((header >> 4) & 0xfff))
            count = 0
        elif opcode == 7:
            packet["kind"] = "end_segment"
            packets.append(packet)
            result["trailing_words"] = len(words) - cursor - 1
            break
        elif opcode in (1, 3, 4, 5):
            packet.update(kind={1: "inc", 3: "non_inc", 4: "immediate", 5: "one_inc"}[opcode],
                          subchannel=(header >> 13) & 7, method=hex((header & 0xfff) * 4))
            count = (header >> 16) & 0x1fff
            if opcode == 4:
                packet["immediate"] = hex(count)
                count = 0
        elif opcode in (0, 2) and tertiary == 0:
            packet.update(kind="legacy_inc" if opcode == 0 else "legacy_non_inc",
                          subchannel=(header >> 13) & 7, method=hex(header & 0x1ffc))
            count = (header >> 18) & 0x7ff
        else:
            result["decode_error"] = f"unsupported header {hex(header)} at byte {cursor * 4}"
            break
        end = cursor + 1 + count
        if end > len(words):
            result["decode_error"] = f"truncated packet at byte {cursor * 4}: {count} operands"
            break
        data = [hex(word) for word in words[cursor + 1:end]]
        packet["data"] = data
        packets.append(packet)
        if header == 0x20038090:
            groups.append({"offset": cursor * 4, "methods": ["0x240", "0x244", "0x248"],
                           "operands": data})
        cursor = end
    return result


def capture(state, read):
    result = {"registers": state}
    try:
        selected = stage(state)
        if selected is None or state["gp_get"] != state["gp_fetch"]:
            raise ValueError("no unambiguous fetched CE0 entry at a matching header")
        label, expected_get = selected
        result["stage"] = label
        log_entries = (state["gp_base_hi"] >> 16) & 0x1f
        if not 1 <= log_entries <= 16:
            raise ValueError("invalid or unsupported GPFIFO ring size")
        entries = 1 << log_entries
        if not all(0 <= state[key] < entries for key in ("gp_get", "gp_put")):
            raise ValueError("GP counters are outside the ring")
        slot = (state["gp_get"] - 1) & (entries - 1)
        gp = address(state["gp_base"] & ~7, state["gp_base_hi"]) + 8 * slot
        gp_bytes = read(gp, 8)
        gp0, gp1 = struct.unpack("<II", gp_bytes)
        pb = address(gp0 & ~3, gp1)
        size = ((gp1 >> 10) & 0x1fffff) * 4
        get_delta = address(state["get"] & ~3, state["get_hi"]) - pb
        fetch_delta = address(state["pb_fetch"] & ~3, state["pb_fetch_hi"]) - pb
        result.update(gp_slot=slot, gp_va=hex(gp), gp_words=[hex(gp0), hex(gp1)],
                      push_va=hex(pb), push_size=size, get_delta=get_delta,
                      fetch_delta=fetch_delta)
        if label == LATE_STAGE:
            if not 0 < size <= MAX_LATE_BYTES or get_delta != size or fetch_delta != size:
                raise ValueError("late sample does not end at a bounded GPFIFO segment boundary")
            if state["pb_fetch_hi"] >> 11:
                raise ValueError("stock end sample still has outstanding fetch length")
        elif size != 32 or get_delta != expected_get or not get_delta <= fetch_delta <= size:
            raise ValueError("entry length or relative GET/PB_FETCH does not match the CE0 sample")
        # A late sample's pointers are one-past-end. Read only the segment.
        words = struct.unpack(f"<{size // 4}I", read(pb, size))
        if read(gp, 8) != gp_bytes:
            raise ValueError("GPFIFO slot changed during snapshot")
        result["push_words"] = [hex(word) for word in words]
        result["packet_matches"] = size == 32 and all(
            want is None or have == want for have, want in zip(words, CE_PACKET, strict=True)
        )
        if label == LATE_STAGE:
            result.update(decode_segment(words))
            result["packet_shape_matches"] = size == 32 and all(
                index == 5 or want is None or have == want
                for index, (have, want) in enumerate(zip(words, CE_PACKET, strict=True))
            )
            if result["packet_shape_matches"]:
                result["semaphore_payload"] = hex(words[5])
    except (OSError, ValueError, KeyError) as error:
        result["unavailable"] = str(error)
    return result


def watch(source, output, stop, read):
    deadline = time.monotonic() + TIME_LIMIT
    matched = set()
    seen = 0
    while time.monotonic() < deadline and seen < MAX_CANDIDATES:
        offset = source.tell()
        line = source.readline(8193)
        if len(line) > 8192:
            break
        if not line.endswith("\n"):
            source.seek(offset)
            if stop.is_set():
                break
            stop.wait(0.001)
            continue
        row = json.loads(line)
        result = capture(row["state"], read)
        result.update(unit=row["unit"], elapsed=row["elapsed"])
        output.write(json.dumps(result) + "\n")
        output.flush()
        seen += 1
        if result.get("packet_matches"):
            matched.add(result["stage"])
            if len(matched) == len(STAGES):
                break


def main():
    if len(sys.argv) != 6:
        raise SystemExit("usage: stock_ce0_owned.py MMIO_JSONL OWNED_JSONL READY GPU_NODE PROBE.py")
    source_path, output_path, ready, gpu_node, probe = sys.argv[1:]
    read = partial(read_owned, node_paths=("/dev/nvidiactl", gpu_node))
    with open(source_path, encoding="utf-8") as source, open(output_path, "x", encoding="utf-8") as output:
        stop = threading.Event()
        thread = threading.Thread(target=watch, args=(source, output, stop, read), daemon=True)
        thread.start()
        Path(ready).touch(exist_ok=False)
        try:
            sys.argv = [probe]
            sys.path.insert(0, str(Path(probe).resolve().parent))
            runpy.run_path(probe, run_name="__main__")
        finally:
            stop.set()
            thread.join()


if __name__ == "__main__":
    main()
