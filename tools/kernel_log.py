#!/usr/bin/env python3
"""Print the kernel log in the format of dmesg, with the line MISSING wherever records are missing and with USERSPACE
before the text of each record that a program wrote to /dev/kmsg. It starts at the oldest record, also after a
`dmesg --clear`.

dmesg leaves the sequence numbers out, and goes on without a word when the kernel overwrites records that it has not
read yet. It does not say either who wrote a line. This is for a tool that concludes something from a line of the
driver, or from one that is not there: it asks with --last before it starts, and gets with --after what came since then.
Needs root, like /dev/kmsg.
"""
import argparse
from collections.abc import Iterator
import os
import re
from typing import NamedTuple

MISSING = "kernel log records are missing here"
USERSPACE = "userspace: "
# Documentation/ABI/testing/dev-kmsg: "priority,sequence,microseconds,flags[,more];text", then lines with " key=value".
# The priority is 8 * facility + level, and only the kernel itself has facility 0.
RECORD = re.compile(rb"(\d+),(\d+),(\d+),[^,;\n]+(?:,[^;\n]*)?;([^\n]*)\n(?: [^ =\n]+=[^\n]*\n)*")


class Record(NamedTuple):
    sequence: int
    line: str


def records(fd: int, last: int | None = None) -> Iterator[Record | None]:
    """The log from the oldest record to the newest one, or what came after the one with the number `last`. None stands
    for missing records. Numbers that do not grow are an error: such a record could be from before `last`. `fd` is
    /dev/kmsg, opened with O_NONBLOCK."""
    read = -1
    expected = None if last is None else last + 1
    unclear = False  # whether something was missing since the record before
    while True:
        try:
            data = os.read(fd, 1 << 16)  # each read gives one record
            if not data:
                raise EOFError("/dev/kmsg does not end")
            fields = RECORD.fullmatch(data)
        except BlockingIOError:
            if unclear:
                yield None
            return
        except BrokenPipeError:  # the next record was overwritten, and the read after this goes on behind the gap
            fields = None
        if fields is None:
            unclear = True
            continue
        priority, sequence, time = (int(field) for field in fields.groups()[:3])
        if sequence <= read:
            raise ValueError(f"/dev/kmsg gives record {sequence} after record {read}")
        read = sequence
        if last is not None and sequence <= last:
            unclear = False  # what was missing is older still
            continue
        if unclear or expected not in (None, sequence):
            yield None
        expected, unclear = sequence + 1, False
        yield Record(sequence, f"[{time // 10**6:5}.{time % 10**6:06}] {USERSPACE if priority >= 8 else ''}"
                               f"{fields[4].decode(errors='replace')}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    which = parser.add_mutually_exclusive_group()
    which.add_argument("--last", action="store_true", help="print only the number of the newest record")
    which.add_argument("--after", type=int, metavar="NUMBER", help="print only what came after this record")
    arguments = parser.parse_args()
    if arguments.after is not None and arguments.after < 0:
        parser.error("the number of a record is not negative")
    newest = None
    for record in records(os.open("/dev/kmsg", os.O_RDONLY | os.O_NONBLOCK), arguments.after):
        newest = record
        if not arguments.last:
            print(record.line if record else MISSING)
    if arguments.last:
        if newest is None:
            raise SystemExit("the newest record of the kernel log is not known")
        print(newest.sequence)


if __name__ == "__main__":
    main()
