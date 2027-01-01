#!/usr/bin/env bash
# Host regression for server-edition power permissions (uid.c + session policy).
set -euo pipefail
cd "$(dirname "$0")/.."
HOSTCC="${HOSTCC:-cc}"
mkdir -p build/tests
for mode in 0 1; do
    "$HOSTCC" -Iarch/x86_64/include -Iinclude -Ikernel -O2 -Wall -Wextra -Werror \
        -DCONFIG_NOVUS_SERVER=$mode -DEXPECT_SERVER_MODE=$mode \
        -DNOVUS_HOSTED_BUILD=1 \
        scripts/server-power-selftest.c \
        -o "build/tests/server-power-selftest-$mode"
    "build/tests/server-power-selftest-$mode"
done
