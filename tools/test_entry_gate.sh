#!/bin/sh
# Host test of the entry gate (kernel-open/nvidia/entry_gate.c), plain and under ThreadSanitizer where it works.
set -eu
TASK_ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
cd "$TASK_ROOT"
TASK_OUT="$TASK_ROOT/target/entry-gate"
mkdir -p "$TASK_OUT"
cc -std=gnu11 -O1 -Wall -Wextra -Werror -pthread tests/entry-gate/fixture.c -o "$TASK_OUT/fixture"
"$TASK_OUT/fixture"
# a compiler can accept the option without a runtime to start the program with
printf 'int main(void) { return 0; }\n' > "$TASK_OUT/probe.c"
if cc -pthread -fsanitize=thread "$TASK_OUT/probe.c" -o "$TASK_OUT/probe" 2>/dev/null && "$TASK_OUT/probe" 2>/dev/null; then
    cc -std=gnu11 -O1 -g -pthread -fsanitize=thread -DNV_RS_GATE_TSAN \
        tests/entry-gate/fixture.c -o "$TASK_OUT/fixture-tsan"
    logs=$(mktemp -d "$TASK_OUT/tsan.XXXXXX")
    trap 'rm -f "$logs/out" "$logs/err"; rmdir "$logs"' EXIT
    address='0x[[:xdigit:]]{1,16}'
    mapping_error="FATAL: ThreadSanitizer: unexpected memory mapping $address-$address"
    for attempt in 1 2 3; do
        status=0
        "$TASK_OUT/fixture-tsan" >"$logs/out" 2>"$logs/err" || status=$?
        cat "$logs/out"
        cat "$logs/err" >&2
        if [ "$status" -eq 0 ]; then
            break
        fi
        # The probe can start even when the next process collides with TSan's
        # address space. Compare the first matching line to the entire stderr
        # so a race report, main's marker or even a second fatal rules out retry.
        if [ "$status" -ne 66 ] || [ "$attempt" -eq 3 ] ||
            [ -s "$logs/out" ] || [ ! -s "$logs/err" ] ||
            ! LC_ALL=C grep -aExm 1 "$mapping_error" "$logs/err" | cmp -s - "$logs/err"; then
            exit "$status"
        fi
        echo "test_entry_gate: retrying TSan startup after attempt $attempt of 3" >&2
    done
else
    echo "test_entry_gate: ThreadSanitizer does not work here, skipped"
fi
