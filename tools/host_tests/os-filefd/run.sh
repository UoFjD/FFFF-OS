#!/usr/bin/env bash
# Host-side offline tests for os/src/fs/fileobj.rs (Wave 1 group C).
set -euo pipefail

HERE="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
ROOT="$(cd -- "$HERE/../../.." && pwd -P)"
OUT="$ROOT/build/host_tests/os-filefd"
ABI_OUT="$ROOT/build/abi_gen"
mkdir -p "$OUT" "$ABI_OUT"

python3 -B "$ROOT/tools/abi_gen.py" --out "$ABI_OUT" >/dev/null
RUSTC_BIN="${RUSTC:-rustc}"
OUT_DIR="$ABI_OUT" "$RUSTC_BIN" --edition=2021 --test "$HERE/test.rs" -o "$OUT/os-filefd-test"
"$OUT/os-filefd-test" "$@"
