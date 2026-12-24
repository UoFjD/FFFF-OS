#!/usr/bin/env bash
# Run offline host-side tests for os/src/shell_parse.rs.
set -euo pipefail
here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
repo="$(cd -- "$here/../../.." && pwd -P)"
# shellcheck disable=SC1091
source "$repo/tools/env.sh"
CARGO_TARGET_DIR="$repo/build/host_tests/os-shell" \
    "$CARGO" test --manifest-path "$here/Cargo.toml" --offline "$@"
