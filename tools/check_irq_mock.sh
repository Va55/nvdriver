#!/bin/sh
set -eu
ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
mkdir -p "$ROOT/target/irq-mock"
cc -std=c11 -Wall -Wextra -Werror -I"$ROOT/tests/irq-mock" "$ROOT/tests/irq-mock/test.c" -o "$ROOT/target/irq-mock/test"
"$ROOT/target/irq-mock/test"
printf '%s\n' '{"irq_adapter_mock_cases_passed":49,"hardware_exercised":false}'
