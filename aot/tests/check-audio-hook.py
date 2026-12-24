import struct
import sys
from pathlib import Path


def s16(value):
    return max(-32768, min(32767, round(value * 32768)))


arm, q26 = (Path(path).read_bytes() for path in sys.argv[1:])
assert len(arm) == len(q26) == 1304
assert q26[:392] == arm[:392], "short FIRs or unrelated leaves changed"
assert q26[1000:] == arm[1000:], "late overflow did not restore the guest output/state"

for step, offset in (("unit", 392), ("variable", 696)):
    # Only the 32 pairs between the first and last calls may differ.
    first, final = offset + 8, offset + 33 * 8
    assert q26[offset:first] == arm[offset:first], f"{step}: first pair"
    assert q26[final:final + 24] == arm[final:final + 24], f"{step}: final pair and q16"
    assert q26[final + 32:final + 40] == arm[final + 32:final + 40], f"{step}: cursor"
    actual = list(struct.iter_unpack("<ff", q26[first:final]))
    reference = list(struct.iter_unpack("<ff", arm[first:final]))
    for pair, ((left, right), (fp_left, fp_right)) in enumerate(zip(actual, reference), 1):
        assert abs(left - fp_left) <= 1e-6, (step, pair, left, fp_left)
        assert right == 0 and 0 < fp_right <= 1e-6, f"{step}: pair {pair} missed the hook"
        for value, expected in ((left, fp_left), (right, fp_right)):
            assert abs(s16(value) - s16(expected)) <= 1, (step, pair, value, expected)
    print(f"AOT audio {step}-step hook PASS")
print("AOT audio overflow fallback PASS")
