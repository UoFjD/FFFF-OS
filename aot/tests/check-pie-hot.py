import struct
import sys
from pathlib import Path

build = Path(sys.argv[1])
_, entry, _ = Path(sys.argv[2]).read_text().splitlines()[0].split()
guest_entry = 0x10000000 + int(entry, 16)

image = (build / "pie-info.bin").read_bytes()
base, count, map_offset = struct.unpack_from("<3Q", image)
hot_bytes, = struct.unpack_from("<Q", image, len(image) - 8)
index = (guest_entry - base) // 4
assert 0 <= index < count
with (build / "pie-code.bin").open("rb") as code:
    code.seek(map_offset + 4 * index)
    offset, = struct.unpack("<I", code.read(4))
assert offset < hot_bytes, f"profiled FP entry at 0x{offset:x} is outside hot prefix 0x{hot_bytes:x}"

# Count FEQ.S in the speculative path up to its first observable store.
with (build / "pie-code.bin").open("rb") as code:
    code.seek(offset)
    guards = 0
    while code.tell() < hot_bytes:
        low, = struct.unpack("<H", code.read(2))
        if low & 3 != 3:
            if low & 0xe003 == 0xe000:  # C.SD
                break
            continue
        high, = struct.unpack("<H", code.read(2))
        word = high << 16 | low
        if word & 0x707f == 0x3023:  # SD stores the two samples together.
            break
        if word & 0xfe00707f == 0xa0002053:
            guards += 1
    else:
        raise AssertionError("missing aligned sample store in hot FP leaf")
assert guards == 3, f"expected two output-lane NaN guards and one independent guard, got {guards}"
