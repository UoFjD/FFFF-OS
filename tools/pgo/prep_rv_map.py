#!/usr/bin/env python3
"""Precompute RV64 (.aot_code) -> ARM64 guest_pc + BB table for the PGO plugin.

Ported from the existing portable generator.  All paths are CLI arguments; no
host or p-stage build paths are embedded.
"""

import argparse
import os
import struct
import subprocess

ELF_RV = ""
ELF_ARM = ""
OUT_DIR = ""
PREV_EDGES = ""


def get_sections(elf_path):
    out = subprocess.check_output(["readelf", "-W", "-S", elf_path], text=True)
    secs = {}
    for line in out.splitlines():
        p = line.split()
        if len(p) >= 7 and p[0].startswith("[") and p[1].startswith("."):
            secs[p[1]] = (int(p[3], 16), int(p[4], 16), int(p[5], 16))
        elif len(p) >= 8 and p[0] == "[" and p[2].startswith("."):
            secs[p[2]] = (int(p[4], 16), int(p[5], 16), int(p[6], 16))
    return secs


def signed(val, bits):
    sign = 1 << (bits - 1)
    return (val ^ sign) - sign


def is_indirect(w):
    # BR, BLR, RET
    return (w & 0xFFDFFC1F) == 0xD61F0000 or (w & 0xFFFFFC1F) == 0xD65F0000


def branch_target(w, pc):
    if (w & 0x7C000000) == 0x14000000:  # B / BL
        return pc + 4 * signed(w & 0x3FFFFFF, 26)
    if (w & 0xFF000010) == 0x54000000:  # B.cond
        return pc + 4 * signed((w >> 5) & 0x7FFFF, 19)
    if (w & 0x7E000000) == 0x34000000:  # CBZ / CBNZ
        return pc + 4 * signed((w >> 5) & 0x7FFFF, 19)
    if (w & 0x7E000000) == 0x36000000:  # TBZ / TBNZ
        return pc + 4 * signed((w >> 5) & 0x3FFF, 14)
    return None


def main():
    os.makedirs(OUT_DIR, exist_ok=True)
    rv_s = get_sections(ELF_RV)
    arm_s = get_sections(ELF_ARM)

    sym_out = subprocess.check_output(["nm", ELF_RV], text=True)
    aot_image_va = None
    for line in sym_out.splitlines():
        p = line.split()
        if len(p) == 3 and p[2] == "aot_image":
            aot_image_va = int(p[0], 16)
            break
    assert aot_image_va is not None

    ro_va, ro_off, _ = rv_s[".rodata"]
    code_va, code_off, _ = rv_s[".aot_code"]
    with open(ELF_RV, "rb") as f:
        f.seek(ro_off + (aot_image_va - ro_va))
        lo, count, map_offset, rx_size = struct.unpack("<4Q", f.read(32))
        f.seek(code_off + map_offset)
        mp = struct.unpack(f"<{count}I", f.read(count * 4))

    guest_bias = 0x10000000
    image_begin = lo - guest_bias
    image_end = image_begin + count * 4
    print(
        f"image=[{image_begin:#x}, {image_end:#x}) count={count} map_offset={map_offset:#x}"
    )

    # Load executable sections from ARM64 ELF (.plt, .text, .init, .fini)
    code_words = bytearray(count)
    arm_words = [0] * count
    with open(ELF_ARM, "rb") as f:
        for sname in (".init", ".plt", ".text", ".fini"):
            if sname not in arm_s:
                continue
            sva, soff, ssz = arm_s[sname]
            if sva < image_begin or sva + ssz > image_end:
                continue
            f.seek(soff)
            data = f.read(ssz)
            words = struct.unpack(f"<{ssz // 4}I", data)
            idx0 = (sva - image_begin) // 4
            for k, w in enumerate(words):
                arm_words[idx0 + k] = w
                code_words[idx0 + k] = 1
            print(f"  loaded {sname}: {sva:#x}..{sva + ssz:#x} ({ssz // 4} words)")

    # Collect BB entries identically to aot/src/pie.cpp:
    # 1) R_AARCH64_RELATIVE code pointers
    # 2) Direct/conditional branch targets
    # 3) Post-branch fallthroughs
    # 4) Previous indirect branch targets (catch switch tables too!)
    entries = bytearray(count)
    rel_out = subprocess.check_output(["readelf", "-W", "-r", ELF_ARM], text=True)
    for line in rel_out.splitlines():
        if "R_AARCH64_RELATIVE" not in line:
            continue
        p = line.split()
        try:
            addend = int(p[-1], 16)
        except ValueError:
            continue
        if image_begin <= addend < image_end and (addend & 3) == 0:
            idx = (addend - image_begin) // 4
            if code_words[idx]:
                entries[idx] = 1

    # Also seed entries from previous indirect edges if present (switch tables)
    prev_edges = PREV_EDGES
    if prev_edges and os.path.exists(prev_edges):
        with open(prev_edges) as f:
            for line in f:
                p = line.split()
                if len(p) >= 2:
                    to = int(p[1], 16)
                    if image_begin <= to < image_end and (to & 3) == 0:
                        idx = (to - image_begin) // 4
                        if code_words[idx]:
                            entries[idx] = 1

    for i in range(count):
        if not code_words[i]:
            continue
        pc = image_begin + i * 4
        w = arm_words[i]
        tgt = branch_target(w, pc)
        if tgt is not None:
            if image_begin <= tgt < image_end and (tgt & 3) == 0:
                tidx = (tgt - image_begin) // 4
                if code_words[tidx]:
                    entries[tidx] = 1
            if i + 1 < count and code_words[i + 1]:
                entries[i + 1] = 1
        elif is_indirect(w):
            if i + 1 < count and code_words[i + 1]:
                entries[i + 1] = 1

    # Partition into ARM64 basic blocks (1-based bb_id)
    bb_start_of_idx = [0] * count  # 0 if not BB start, else bb_id (1..num_bbs)
    bbs = []  # (start_gpc, end_gpc, last_word)
    i = 0
    while i < count:
        if not code_words[i]:
            i += 1
            continue
        first = i
        while True:
            w = arm_words[i]
            pc = image_begin + i * 4
            i += 1
            if is_indirect(w) or branch_target(w, pc) is not None:
                break
            if i >= count or not code_words[i] or entries[i]:
                break
        bb_id = len(bbs) + 1
        bb_start_of_idx[first] = bb_id
        bbs.append(
            (image_begin + first * 4, image_begin + (i - 1) * 4, arm_words[i - 1])
        )

    print(f"Partitioned {len(bbs)} ARM64 basic blocks")

    # Build rv_off -> (guest_pc, bb_id, flags) sorted table.
    # Handle collisions where mp[i] == mp[i+1] (0-byte lowered insn):
    # - Keep bb_id from the first insn in collision (if it's a BB start)
    # - Keep guest_pc/IS_INDIRECT from the last insn in collision (the one that emitted RV64 code)
    # Note: dispatch stub sits at the tail right before map_offset.
    rv_entries = {}
    max_rv_off = 0
    for i in range(count):
        if not code_words[i]:
            continue
        rv_off = mp[i]
        if rv_off >= map_offset:
            continue
        if rv_off > max_rv_off:
            max_rv_off = rv_off
        gpc = image_begin + i * 4
        w = arm_words[i]
        bb_id = bb_start_of_idx[i]
        flags = 1 if is_indirect(w) else 0
        if bb_id:
            flags |= 2
        if rv_off not in rv_entries:
            rv_entries[rv_off] = [gpc, bb_id, flags]
        else:
            prev = rv_entries[rv_off]
            # Merge bb_id if not yet set, update gpc and indirect flag to later emitter
            if prev[1] == 0 and bb_id != 0:
                prev[1] = bb_id
            prev[0] = gpc
            prev[2] |= flags

    sorted_offs = sorted(rv_entries.keys())
    # Safe dispatch_start: lookup stub is right before map_offset (~1.5KB tail after max_rv_off).
    # Give max_rv_off 64 bytes for its own RV64 expansion (max insn expansion is <64B).
    dispatch_start = min(map_offset, max_rv_off + 64)
    print(
        f"Unique mapped RV64 insn entries: {len(sorted_offs)}, max_rv_off={max_rv_off:#x}, dispatch_start={dispatch_start:#x}"
    )

    map_path = os.path.join(OUT_DIR, "rv_map.bin")
    with open(map_path, "wb") as f:
        # Header: 6 x uint64: magic, rv_base, dispatch_start, map_offset, num_entries, num_bbs
        f.write(
            struct.pack(
                "<6Q",
                0x50474F4D41503031,
                code_va,
                dispatch_start,
                map_offset,
                len(sorted_offs),
                len(bbs),
            )
        )
        buf = bytearray(len(sorted_offs) * 16)
        for k, rv_off in enumerate(sorted_offs):
            gpc, bb_id, flags = rv_entries[rv_off]
            struct.pack_into("<4I", buf, k * 16, rv_off, gpc, bb_id, flags)
        f.write(buf)

    meta_path = os.path.join(OUT_DIR, "bbs_meta.bin")
    with open(meta_path, "wb") as f:
        text_va, _, text_sz = arm_s[".text"]
        plt_va, _, plt_sz = arm_s[".plt"]
        f.write(
            struct.pack(
                "<6Q",
                len(bbs),
                image_begin,
                text_va,
                text_va + text_sz,
                plt_va,
                plt_va + plt_sz,
            )
        )
        buf = bytearray(len(bbs) * 12)
        for k, (sg, eg, lw) in enumerate(bbs):
            struct.pack_into("<3I", buf, k * 12, sg, eg, lw)
        f.write(buf)

    print(
        f"Wrote {map_path} ({os.path.getsize(map_path) / 1048576:.1f} MiB) and {meta_path} ({os.path.getsize(meta_path) / 1048576:.1f} MiB)"
    )


def cli() -> int:
    global ELF_RV, ELF_ARM, OUT_DIR, PREV_EDGES
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--elf-rv", required=True)
    parser.add_argument("--elf-arm", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--prev-edges", default="")
    args = parser.parse_args()
    ELF_RV = args.elf_rv
    ELF_ARM = args.elf_arm
    OUT_DIR = args.out
    PREV_EDGES = args.prev_edges
    main()
    return 0


if __name__ == "__main__":
    raise SystemExit(cli())
