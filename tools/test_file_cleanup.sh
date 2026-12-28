#!/bin/sh
set -eu
TASK_ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
cd "$TASK_ROOT"
TASK_OUT="$TASK_ROOT/target/file-cleanup"
mkdir -p "$TASK_OUT"
cc -std=c11 -Wall -Wextra -Werror -pthread -g -O1 -fsanitize=address,undefined tests/file-cleanup/fixture.c -o "$TASK_OUT/fixture"
ASAN_OPTIONS=detect_leaks=1 "$TASK_OUT/fixture"
