#!/usr/bin/env bash
set -euo pipefail
work=${WORK:-$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)}
dir="${MIMALLOC_OUT:-${TMPDIR:-/tmp}/ffff-mimalloc}"
run_dir=$PWD
version=2.2.4
archive=mimalloc-$version.tar.gz
cc=${RV_CROSS:-riscv64-buildroot-linux-gnu-}gcc
mkdir -p "$dir"
cd "$dir"
if [[ ! -f $archive ]]; then
    curl -fLsS --retry 2 "https://codeload.github.com/microsoft/mimalloc/tar.gz/refs/tags/v$version" -o "$archive.tmp"
    mv "$archive.tmp" "$archive"
fi
echo "754a98de5e2912fddbeaf24830f982b4540992f1bab4a0a8796ee118e0752bda  $archive" | sha256sum -c - >&2
tar -xf "$archive"
src="$dir/mimalloc-$version"
"$cc" -O3 -march=rv64gc_zba_zbb_zbs_zicond -mabi=lp64d -DNDEBUG \
    -DMI_SHARED_LIB -DMI_SHARED_LIB_EXPORT -DMI_MALLOC_OVERRIDE -fPIC -shared \
    -I"$src/include" "$src/src/static.c" -pthread -ldl -latomic -o "$dir/libmimalloc.so.tmp"
mv "$dir/libmimalloc.so.tmp" "$dir/libmimalloc.so"
if (( $# )); then
    cd "$run_dir"
    exec "${QEMU_RV:-qemu-riscv64}" \
        -cpu rv64,zba=true,zbb=true,zbs=true,zicond=true -E "LD_PRELOAD=$dir/libmimalloc.so" \
        -E MIMALLOC_ALLOW_LARGE_OS_PAGES=1 "$@"
fi
