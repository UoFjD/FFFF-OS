#!/usr/bin/env bash
# Run offline host-side Mock tests for os/src/mm (accounting/OOM/msync/cache budget).
set -euo pipefail
here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
repo="$(cd -- "$here/../../.." && pwd -P)"
# shellcheck disable=SC1091
source "$repo/tools/env.sh"
export CARGO_TARGET_DIR="$repo/build/host_tests/os-memory"
exec "$CARGO" test --manifest-path "$here/Cargo.toml" --offline "$@"
