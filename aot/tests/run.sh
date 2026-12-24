#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "$0")/.."
work=${WORK:-$(pwd)/../build}
build=${BUILD:-$work/builds/aot-m2}
cross=${CROSS:-$work/builds/aot-m1/cross/usr/bin/aarch64-linux-gnu-}
arm=${QEMU_ARM:-$work/builds/qemu-10.2.2-build/qemu-aarch64}
rv=${QEMU_RV:-$work/tools/root/usr/bin/qemu-riscv64}
"${cross}as" -o "$build/cases.o" tests/cases.S
"${cross}ld" -T tests/guest.ld -o "$build/cases.aarch64" "$build/cases.o"
"$arm" "$build/cases.aarch64" > "$build/cases.arm.bin"
test "$(wc -c < "$build/cases.arm.bin")" = 1880
if [[ ! -x "$build/aot" ]]; then
    echo 'RV64 translation executable is missing' >&2
    exit 1
fi
"$build/aot" analyze "$build/cases.aarch64" "$build/cases" > "$build/cases.analysis.txt"
grep -Eq '^\.rodata relative switch sites 1, remaining BR 1, BLR 1, non-table total 2$' "$build/cases.analysis.txt"
"$build/aot" rewrite "$build/cases.aarch64" "$build/cases.riscv64" aot_entry
env -i PATH=/usr/bin:/bin HOME=/tmp "$rv" -cpu rv64,zba=true,zbb=true,zbs=true,zicond=true -d in_asm -D "$build/cases.rv.asm" \
    "$build/cases.riscv64" > "$build/cases.rv.bin"
cmp "$build/cases.arm.bin" "$build/cases.rv.bin"
for pattern in 'czero\.eqz' 'czero\.nez' 'sh3add' 'roriw' 'bexti' 'beq[[:space:]]+a3,a4' 'bgtu[[:space:]]+a4,a3'; do
    grep -Eq "(^|[^[:alnum:]_])$pattern([^[:alnum:]_]|$)" "$build/cases.rv.asm"
done
"${cross}objcopy" -O binary --only-section=.text "$build/cases.aarch64" "$build/cases.text"
python3 - "$build/cases.text" "$build/cases.riscv64" <<'PYTHON'
import struct
import sys
from pathlib import Path

guest, host = (Path(path).read_bytes() for path in sys.argv[1:])
phoff, = struct.unpack_from("<Q", host, 32)
phsize, phnum = struct.unpack_from("<HH", host, 54)
headers = (struct.unpack_from("<II6Q", host, phoff + i * phsize) for i in range(phnum))
_, _, off, _, _, size, _, _ = next(h for h in headers if h[:2] == (1, 5))
mapping = host[off + size - len(guest):off + size]
words = [x for x, in struct.iter_unpack("<I", guest)]
pcs = [x for x, in struct.iter_unpack("<I", mapping)]
hints = [i for i, w in enumerate(words) if w in (0xf9800000, 0xf89fd000)]
assert len(hints) == 2 and all(pcs[i] == pcs[i + 1] for i in hints), "PRFM/PRFUM emitted code"
direct = [i for i, w in enumerate(words) if (w & 0xfc000000) == 0x14000000]
assert direct
for i in direct:
    half, = struct.unpack_from("<H", host, off + pcs[i])
    target = i + ((words[i] & 0x3ffffff) ^ 0x2000000) - 0x2000000
    delta = pcs[target] - pcs[i]
    if -2048 <= delta <= 2046:
        assert half & 0xe003 == 0xa001, "short direct branch should use C.J"
    else:
        assert half & 0xfff == 0x06f, "near direct branch should use JAL x0"
PYTHON
printf '%s bytes matched bit-for-bit across ARM64 and RV64\n' "$(wc -c < "$build/cases.rv.bin")"
