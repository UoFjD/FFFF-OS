"""Check B2 encodings and model the lookup table without executing custom opcodes."""

from bisect import bisect_right
from collections import Counter
from itertools import accumulate
from pathlib import Path
import mmap
import random
import re
import struct
import subprocess
import sys


LOOKUP = 0x0006878B
FILL_TRANSLATED = 0x02F6900B
FILL_NATIVE = 0x02D6900B
FLUSH = 0x0400200B
# Exact NaxAotLookupPlugin decode masks:
#   TypeR M"000000000000-----000-----0001011"
#   fill  M"0000001----------001000000001011"
#   flush M"00000100000000000010000000001011"
LOOKUP_MASK, LOOKUP_VALUE = 0xFFF0707F, 0x0000000B
FILL_MASK, FILL_VALUE = 0xFE007FFF, 0x0200100B
FLUSH_MASK, FLUSH_VALUE = 0xFFFFFFFF, 0x0400200B
GUEST_BASE = 0x10000000
HOST_BASE = 0x40000000
MIN_HIT_RATE = 0.85


def signed(value, width):
    sign = 1 << (width - 1)
    return (value ^ sign) - sign


def width(word):
    return 4 if word & 3 == 3 else 2


def branch_target(pc, word):
    if width(word) == 4 and word & 0x7F == 0x63:
        imm = (word >> 31) << 12 | (word >> 7 & 1) << 11
        imm |= (word >> 25 & 63) << 5 | (word >> 8 & 15) << 1
        return pc + signed(imm, 13)
    if width(word) == 4 and word & 0x7F == 0x6F:
        imm = (word >> 31) << 20 | (word >> 12 & 255) << 12
        imm |= (word >> 20 & 1) << 11 | (word >> 21 & 1023) << 1
        return pc + signed(imm, 21)
    if width(word) == 2 and word & 0xC003 == 0xC001:  # C.BEQZ / C.BNEZ
        imm = (word >> 12 & 1) << 8 | (word >> 5 & 3) << 6
        imm |= (word >> 2 & 1) << 5 | (word >> 10 & 3) << 3 | (word >> 3 & 3) << 1
        return pc + signed(imm, 9)
    if width(word) == 2 and word & 0xE003 == 0xA001:  # C.J
        imm = (word >> 12 & 1) << 11 | (word >> 8 & 1) << 10 | (word >> 9 & 3) << 8
        imm |= (word >> 6 & 1) << 7 | (word >> 7 & 1) << 6 | (word >> 2 & 1) << 5
        imm |= (word >> 11 & 1) << 4 | (word >> 3 & 7) << 1
        return pc + signed(imm, 12)
    return None


def zero_branch(word, reg):
    return (width(word) == 4 and word & 0x01FFF07F == reg << 15 | 0x63 or
            width(word) == 2 and word & 0xE383 == 0xC001 | (reg - 8) << 7)


def tail_jump(word, reg):
    return word in (reg << 15 | 0x67, 0x8002 | reg << 7)  # JALR x0 / C.JR


def pair_target(code, pc, register, jump, link=0):
    high, low = code[pc], code[pc + 4]
    assert high & 0xFFF == register << 7 | 0x17, f"missing AUIPC at {pc:#x}"
    consumer = register << 15 | (link << 7 | 0x67 if jump else register << 7 | 0x13)
    assert low & 0xFFFFF == consumer, f"wrong AUIPC consumer at {pc + 4:#x}"
    target = pc + signed(high & 0xFFFFF000, 32) + signed(low >> 20, 12)
    return target & ~1 if jump else target


def check_plugin_masks():
    assert LOOKUP & LOOKUP_MASK == LOOKUP_VALUE
    assert FILL_TRANSLATED & FILL_MASK == FILL_VALUE
    assert FILL_NATIVE & FILL_MASK == FILL_VALUE
    assert FLUSH & FLUSH_MASK == FLUSH_VALUE
    assert set((LOOKUP, FILL_TRANSLATED, FILL_NATIVE, FLUSH)) == {
        LOOKUP,
        FILL_TRANSLATED,
        FILL_NATIVE,
        FLUSH,
    }
    assert not (LOOKUP & FILL_MASK == FILL_VALUE)
    assert not (FILL_TRANSLATED & LOOKUP_MASK == LOOKUP_VALUE)
    assert not (FLUSH & LOOKUP_MASK == LOOKUP_VALUE)
    assert not (FLUSH & FILL_MASK == FILL_VALUE)


def check_image(directory, symbols, enabled):
    guest_base, count, map_offset = struct.unpack_from("<3Q", (directory / "pie-info.bin").read_bytes())
    image = (directory / "pie-code.bin").read_bytes()
    assert map_offset % 4 == 0 and len(image) == map_offset + 4 * count
    code = {}
    pc = 0
    while pc < map_offset:
        word, = struct.unpack_from("<H", image, pc)
        if width(word) == 4:
            word, = struct.unpack_from("<I", image, pc)
        code[pc] = word
        pc += width(word)
    assert pc == map_offset and any(width(word) == 2 for word in code.values())
    guest_map = [offset for offset, in struct.iter_unpack("<I", image[map_offset:])]
    assert all(offset in code for offset in guest_map), "PC map entry is outside an instruction boundary"

    for pc, word in code.items():
        target = branch_target(pc, word)
        if target is not None:
            assert target in code, f"branch at {pc:#x} targets {target:#x}, outside an instruction boundary"
        elif word & 0x7F == 0x17:
            reg = word >> 7 & 31
            jump = code[pc + 4] & 0x7F == 0x67
            target = pair_target(code, pc, reg, jump, code[pc + 4] >> 7 & 31)
            assert target in code or (not jump and target == map_offset)

    custom = [(pc, word) for pc, word in code.items() if word & 0x7F == 0x0B]
    if not enabled:
        assert not custom, "custom-0 instructions require --hw-aot-lookup"
        return []

    words = Counter(word for _, word in custom)
    assert words[LOOKUP] > 0 and words[FILL_TRANSLATED] == words[FILL_NATIVE] == 1
    assert set(words) == {LOOKUP, FILL_TRANSLATED, FILL_NATIVE}, "unexpected custom-0 encoding"
    for word in words:
        assert sum((
            word & LOOKUP_MASK == LOOKUP_VALUE,
            word & FILL_MASK == FILL_VALUE,
            word & FLUSH_MASK == FLUSH_VALUE,
        )) == 1, "custom-0 word does not match plugin decode"
    lookups = [pc for pc, word in custom if word == LOOKUP]
    dispatch_targets = set()
    for pc in lookups:
        branch = pc + 4
        assert zero_branch(code[branch], 15), f"lookup at {pc:#x} must branch on a miss"
        hit = branch + width(code[branch])
        assert tail_jump(code[hit], 15), f"lookup at {pc:#x} must have a local hit jump"
        miss = hit + width(code[hit])
        assert branch_target(branch, code[branch]) == miss
        dispatch_targets.add(pair_target(code, miss, 31, jump=True))
    assert len(dispatch_targets) == 1
    dispatch, = dispatch_targets

    offsets = sorted(set(guest_map)) + [map_offset]
    for site in ("profile_fixture_call", "profile_fixture_return"):
        start = guest_map[(symbols[site] + GUEST_BASE - guest_base) // 4]
        end = offsets[bisect_right(offsets, start)]
        local = [pc for pc in lookups if start < pc < end]
        assert len(local) == 1, f"missing lookup at {site}"
        if site == "profile_fixture_return":
            # The profiled return's direct guard must run before the hardware lookup.
            continuation = guest_map[(symbols["profile_fixture_continuation"] + GUEST_BASE - guest_base) // 4]
            assert any(branch_target(pc, code[pc]) == continuation
                       for pc in code if start <= pc < local[0]), "profile guard must precede lookup"

    translated, = (pc for pc, word in custom if word == FILL_TRANSLATED)
    native, = (pc for pc, word in custom if word == FILL_NATIVE)
    assert dispatch < translated < native
    assert tail_jump(code[translated + 4], 15) and tail_jump(code[native + 4], 13)

    # Check the dispatch edges around the fills, including the PC-map and code-end addresses.
    # Guest-text window is tested first; out-of-window branches to zero/native/import checks.
    not_guest_pc = next(
        pc for pc in sorted(code) if dispatch <= pc < translated and (code[pc] & 0x01FFF07F) == 0x00E7F063
    )
    not_guest = branch_target(not_guest_pc, code[not_guest_pc])
    assert zero_branch(code[not_guest], 13)
    native_branch = not_guest + width(code[not_guest]) + 4  # LUI B, 0x40000
    assert code[native_branch - 4] == 0x40000737
    assert code[native_branch] & 0x01FFF07F == 0x00E6F063  # BGEU A, B
    native_entry = branch_target(native_branch, code[native_branch])
    assert native_entry == native - 12
    assert pair_target(code, native_entry, 14, jump=False) == map_offset
    assert code[native - 4] & 0x01FFF07F == 0x00E6F063  # past-end check
    assert branch_target(native - 4, code[native - 4]) > native + 4
    # ADD V,V,B (possibly C.ADD), immediately after loading the host base.
    add = translated - (2 if code.get(translated - 2) == 0x97BA else 4)
    assert code[add] in (0x97BA, 0x00E787B3) and code[add - 4] == 0x40000737
    assert code[add - 8] == 0x0007E783  # LWU V, 0(V)
    map_add = add - (10 if code.get(add - 10) == 0x97BA else 12)
    assert code[map_add] in (0x97BA, 0x00E787B3)
    assert pair_target(code, map_add - 8, 14, jump=False) == map_offset
    return [word for _, word in custom]


def check_codegen(build, nm):
    guest = build / "pie-arm"
    symbols = {name: int(address, 16) for address, _, name in
               (line.split() for line in subprocess.check_output([nm, "--defined-only", guest], text=True).splitlines())}
    root = build / "aot-lookup"
    root.mkdir(exist_ok=True)
    branch = root / "fixture.edges"
    branch.write_text(f"{symbols['profile_fixture_return']:x} {symbols['profile_fixture_continuation']:x} 100\n")
    layout = root / "fixture.layout"
    layout.write_text(
        f"{symbols['layout_fixture_branch']:x} {symbols['layout_fixture_taken']:x} 1000\n"
        f"{symbols['layout_fixture_jump']:x} {symbols['layout_fixture_return']:x} 900\n"
        f"{symbols['layout_page_split']:x} {symbols['layout_page_middle']:x} 500\n"
    )
    encodings = None
    for packed in (False, True):
        for enabled in (False, True):
            directory = root / f"{'packed' if packed else 'default'}-{'on' if enabled else 'off'}"
            directory.mkdir(exist_ok=True)
            command = [build / "aot", "pie", guest, directory, "--register-cache", "--eager-flags",
                       "--branch-profile", branch]
            if packed:
                command.extend(["--layout-profile", layout])
            if enabled:
                command.append("--hw-aot-lookup")
            result = subprocess.run(command, text=True, stdout=subprocess.PIPE)
            assert result.returncode == 0, "pie-arm translation failed"
            if packed:
                assert "Hot code packed into 2 pages\n" in result.stdout
            words = check_image(directory, symbols, enabled)
            summary = f"Hardware AOT lookup enabled at {words.count(LOOKUP)} indirect jump sites\n"
            if not enabled:
                assert "Hardware AOT lookup" not in result.stdout
            else:
                assert summary in result.stdout
                if packed:
                    assert Counter(words) == Counter(encodings), "layout compaction changed custom instructions"
                else:
                    encodings = words
    print(f"AOT lookup encodings PASS ({encodings.count(LOOKUP)} callsites, including profiled layout)")


class LookupTable:
    def __init__(self):
        self.sets = [{} for _ in range(64)]

    @staticmethod
    def user_pc(pc):
        return 0 <= pc < 1 << 38 and not pc & 1  # Sv39 lower canonical half, halfword aligned.

    def lookup(self, key):
        if not self.user_pc(key):
            return 0
        ways = self.sets[(key >> 2) & 63]
        if key not in ways:
            return 0
        value = ways.pop(key)
        ways[key] = value  # Oldest first, most recently used last.
        return value

    def fill(self, key, value):
        if not self.user_pc(key) or not self.user_pc(value) or not value:
            return
        ways = self.sets[(key >> 2) & 63]
        if key in ways:
            del ways[key]
        elif len(ways) == 2:
            del ways[next(iter(ways))]
        ways[key] = value

    def flush(self):
        for ways in self.sets:
            ways.clear()


def check_table():
    table = LookupTable()
    a, b, c = GUEST_BASE, GUEST_BASE + 0x100, GUEST_BASE + 0x200
    assert table.lookup(a) == 0
    table.fill(a, HOST_BASE)
    table.fill(b, HOST_BASE + 2)
    table.fill(a + 4, HOST_BASE + 8)  # A different set does not evict either way.
    assert table.lookup(a) == HOST_BASE
    table.fill(c, HOST_BASE + 4)
    assert table.lookup(b) == 0 and table.lookup(a) == HOST_BASE
    table.fill(c, HOST_BASE + 6)  # Refill the same key and make its way MRU.
    table.fill(b, HOST_BASE + 2)
    assert table.lookup(a) == 0 and table.lookup(c) == HOST_BASE + 6
    assert table.lookup(a + 4) == HOST_BASE + 8
    for invalid in (1 << 38, 1 << 39, 0xFFFFFFC000000000, HOST_BASE + 1):
        table.fill(invalid, HOST_BASE)
        table.fill(b, invalid)
        assert table.lookup(invalid) == 0 and table.lookup(b) == HOST_BASE + 2
    table.flush()
    assert all(table.lookup(key) == 0 for key in (a, b, c, a + 4))
    table.fill(a, HOST_BASE)
    table.fill(a + 2, a + 2)  # Halfword-aligned native targets keep bit 1 in the key.
    assert table.lookup(a) == HOST_BASE and table.lookup(a + 2) == a + 2


def hit_rate(targets):
    table = LookupTable()
    hits = total = 0
    for key in targets:
        total += 1
        if table.lookup(key):
            hits += 1
        elif key:
            # The replacement policy uses only guest PCs. A valid host PC stands in for dispatch's result.
            table.fill(key, HOST_BASE + key)
    return hits / total


def synthetic_targets(size):
    rng = random.Random(0xB2 + size)
    calls = [GUEST_BASE + 0x10000 + i * 0xB0 for i in range(size // 4)]
    returns = [GUEST_BASE + 0x40004 + i * 0x54 for i in range(size - len(calls))]
    # Skew frequency within the virtual call and polymorphic return populations.
    virtual = rng.choices(calls, weights=[1 / (i + 1) for i in range(len(calls))], k=25000)
    returning = rng.choices(returns, weights=[1 / (i + 1) for i in range(len(returns))], k=25000)
    for i, (call, ret) in enumerate(zip(virtual, returning)):
        yield GUEST_BASE + 0x100000 + i * 4 if rng.random() < 0.05 else call
        yield ret


def factorio_profiles(work):
    # Include the current PGO captures and earlier data-set branch edge reports.
    profiles = set((work / "render_pgo").glob("*.ind.txt"))
    for path in work.rglob("*"):
        name = path.name.lower()
        pgo_profile = name == "branch.edges" or name.endswith((".branch.edges", "_branch_edges.txt"))
        data_set = re.fullmatch(r"actual-ds-.*-edges\.txt", name)
        factorio_named = "factorio" in name and path.suffix in (".edges", ".txt", ".tsv", ".profile")
        branch_named = "branch" in name or "indirect" in name or name.endswith(".edges")
        if pgo_profile or data_set or (factorio_named and branch_named):
            profiles.add(path)
    return sorted(path for path in profiles if path.is_file())


def indirect_targets(profile, elf):
    counts = Counter()
    with profile.open() as rows:
        for row in rows:
            if not row.strip():
                continue
            source, target, count = row.split()
            source, target, count = int(source, 16), int(target, 16), int(count)
            assert count > 0, f"nonpositive edge count in {profile}"
            if elf is not None:
                image, segments = elf
                for start, end, offset in segments:
                    if start <= source <= end - 4 and source % 4 == 0:
                        word, = struct.unpack_from("<I", image, offset + source - start)
                        if word & 0xFFDFFC1F == 0xD61F0000 or word & 0xFFFFFC1F == 0xD65F0000:
                            counts[GUEST_BASE + target if target else 0] += count
                        break
            else:
                # Some captures include direct branches. The report labels this fallback as unfiltered.
                counts[GUEST_BASE + target if target else 0] += count
    return counts


def check_factorio(work):
    profiles = factorio_profiles(work)
    if not profiles:
        print("No Factorio branch profiles found in work/")
        return
    guest = work / "factorio/factorio/bin/arm64/factorio"
    if guest.is_file():
        with guest.open("rb") as binary, mmap.mmap(binary.fileno(), 0, access=mmap.ACCESS_READ) as image:
            phoff, = struct.unpack_from("<Q", image, 32)
            size, count = struct.unpack_from("<HH", image, 54)
            segments = []
            for i in range(count):
                kind, flags, offset, start, _, length = struct.unpack_from("<II4Q", image, phoff + i * size)
                if kind == 1 and flags & 1:  # Executable PT_LOAD
                    segments.append((start, start + length, offset))
            report_factorio(work, profiles, (image, segments))
    else:
        report_factorio(work, profiles, None)


def report_factorio(work, profiles, elf):
    scope = "indirect edges before profile guards" if elf is not None else "unfiltered edges (ARM64 ELF missing)"
    for profile in profiles:
        counts = indirect_targets(profile, elf)
        if not counts:
            print(f"Factorio {profile.relative_to(work)}: no matching indirect edges")
            continue
        targets, weights = zip(*sorted(counts.items()))
        edges = sum(weights)
        # Aggregated profiles have no temporal information. Replay independent weighted draws.
        sample = random.Random(0xB2).choices(targets, cum_weights=list(accumulate(weights)), k=200000)
        rate = hit_rate(sample)
        print(f"Factorio {profile.relative_to(work)}: {rate:.2%} estimated hit rate "
              f"({edges:,} {scope}, sampled from counts without execution order)")


if __name__ == "__main__":
    check_plugin_masks()
    check_codegen(Path(sys.argv[1]).resolve(), sys.argv[2])
    check_table()
    for working_set in (16, 32, 64, 96):
        rate = hit_rate(synthetic_targets(working_set))
        print(f"Synthetic {working_set} hot targets: {rate:.2%} hit rate")
        assert rate >= MIN_HIT_RATE
    check_factorio(Path(sys.argv[3]))
    print("AOT lookup hit-rate verification PASS")
