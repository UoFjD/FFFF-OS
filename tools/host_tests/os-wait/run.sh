#!/usr/bin/env bash
# Host-side offline tests for W2A-WAIT (event scheduler adapter + UART overwrite rings).
set -euo pipefail
here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
repo="$(cd -- "$here/../../.." && pwd -P)"
# shellcheck disable=SC1091
source "$repo/tools/env.sh"
CARGO_TARGET_DIR="$repo/build/host_tests/os-wait" \
    "$CARGO" test --manifest-path "$here/Cargo.toml" --offline "$@"
