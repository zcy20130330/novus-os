#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
HOSTCC="${HOSTCC:-cc}"
mkdir -p build/tests
"$HOSTCC" -Iarch/x86_64/include -Iinclude -Ikernel -O2 -Wall -Wextra -Werror \
    scripts/autoinst-selftest.c kernel/autoinst_cfg.c \
    -o build/tests/autoinst-selftest
build/tests/autoinst-selftest
