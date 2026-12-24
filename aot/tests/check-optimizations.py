"""Check emitted instructions between named guest PCs in the fixture."""
import re
import struct
import subprocess
import sys
from pathlib import Path

build = Path(sys.argv[1])
arm_nm, rv_objdump = sys.argv[2:]
symbols = {}
for line in subprocess.check_output([arm_nm, str(build / "optimizations-arm")], text=True).splitlines():
    address, *_, name = line.split()
    if len(line.split()) == 3:
        symbols[name] = int(address, 16)
base, _, offset, _ = struct.unpack_from("<4Q", (build / "pie-info.bin").read_bytes())
code = build / "pie-code.bin"
mapping = code.read_bytes()

def offsets(first, end):
    return (struct.unpack_from("<I", mapping, offset + symbols[name] - (base - 0x10000000))[0]
              for name in (first, end))

def emitted(first, end):
    lo, hi = offsets(first, end)
    if lo == hi:
        return ""
    return subprocess.check_output([rv_objdump, "-D", "-b", "binary", "-m", "riscv:rv64",
                                    f"--start-address={lo}", f"--stop-address={hi}", str(code)],
                                   text=True)

def uses_vector_stage(first, end):
    return re.search(r"\b(?:76[89]|77[0-9]|78[0-3])\(s0\)", emitted(first, end))

assert not uses_vector_stage("zip_direct", "zip_left_alias"), "non-aliased ZIP used state->stage"
assert uses_vector_stage("zip_left_alias", "zip_right_alias"), "ZIP overwrote its left source"
assert uses_vector_stage("zip_right_alias", "zip_end"), "ZIP overwrote its right source"


def uses_nzcv_write(first, end):
    # The helper path spills/reloads s6 and the inline path writes it directly.
    return re.search(r"\t\s*(?!s[bhwd]\s)\w+\s+s6(?:,|\s|$)", emitted(first, end))

assert not uses_nzcv_write("dead_adcs", "dead_adcs_end"), "dead ADCS wrote NZCV"
assert not uses_nzcv_write("dead_ccmp", "dead_ccmp_end"), "dead CCMP wrote NZCV"


assert not emitted("dead_tst", "dead_tst_end"), "dead TST emitted code"


def fp_loads(first, end):
    return len(re.findall(r"\b(?:c\.)?fl[dw]\b", emitted(first, end)))

assert fp_loads("scalar_start", "scalar_end") == 2, "scalar FP reloaded cached operands"
assert fp_loads("low_vector_start", "low_vector_end") == 4, "two-lane FP reloaded cached operands"
assert fp_loads("long_scalar_start", "long_scalar_end") == 2, "long scalar FP run reloaded operands"
assert fp_loads("long_pair_start", "long_pair_end") == 4, "long two-lane FP run reloaded operands"


def fp_op_count(first, end, op):
    return len(re.findall(rf"\b{op}\b", emitted(first, end)))


assert fp_op_count("minmax_scalar_start", "minmax_scalar_end", r"fmax\.d") == 2
assert fp_op_count("minmax_scalar_start", "minmax_scalar_end", r"fmin\.d") == 2
assert fp_op_count("minmax_snan_start", "minmax_snan_end", r"fmax\.d") == 2
assert fp_op_count("minmax_snan_start", "minmax_snan_end", r"fmin\.d") == 1
assert fp_op_count("minmax_zero_start", "minmax_zero_end", r"fmax\.d") == 2
assert fp_op_count("minmax_pair_start", "minmax_pair_end", r"fmax\.s") == 2
assert fp_op_count("minmax_pair_start", "minmax_pair_end", r"fmin\.s") == 2
assert fp_op_count("minmax_pair_snan_start", "minmax_pair_snan_end", r"fmax\.s") == 2
assert fp_op_count("minmax_pair_snan_start", "minmax_pair_snan_end", r"fmin\.s") == 2

# Verify T8 outlined numeric NaN recovery: hot path uses 2x feq + and + bne +
# outlined jalr call with zero inline fclass instructions.
for first, end, feq_op, ops in (
    ("minmax_scalar_start", "minmax_scalar_end", r"feq\.d", 4),
    ("minmax_snan_start", "minmax_snan_end", r"feq\.d", 3),
    ("minmax_zero_start", "minmax_zero_end", r"feq\.d", 4),
    ("minmax_pair_start", "minmax_pair_end", r"feq\.s", 4),
    ("minmax_pair_snan_start", "minmax_pair_snan_end", r"feq\.s", 4),
):
    asm = emitted(first, end)
    assert not re.search(r"\bfclass\.[sd]\b", asm), f"{first}: inline fclass leaked into hot path"
    assert len(re.findall(rf"\b{feq_op}\b", asm)) == ops * 2, f"{first}: expected {ops * 2} {feq_op}"
    assert len(re.findall(r"\b(?:c\.)?and\b", asm)) >= ops, f"{first}: missing combined NaN check"
    assert len(re.findall(r"\bjalr\b", asm)) == ops, f"{first}: expected {ops} outlined NaN recovery calls"


# During delayed writeback a signal must see all previously completed results,
# including results whose canonical state slots have not been updated yet.
snapshots = build / "pie-fp-signals.bin"
assert snapshots.exists(), "cached FP runs lack signal snapshots"


def fp_snapshots(first, end, width):
    lo, hi = offsets(first, end)
    actual = []
    for start, stop, count, snapshot_width, *slots in struct.iter_unpack(
            "<IIBB16H2x", snapshots.read_bytes()):
        if lo <= start < stop <= hi:
            assert snapshot_width == width
            actual.append(tuple(slot & 31 for slot in slots[:count]))
    return actual


expected = [(2,), (2, 3), (2, 3, 4)]
actual = fp_snapshots("scalar_start", "scalar_end", 8)
assert actual == expected, f"wrong signal register snapshots for cached scalar run: {actual}"

expected_long = [tuple(range(2, 2 + k)) for k in range(1, 11)] + [tuple(range(2, 12))]
actual = fp_snapshots("long_scalar_start", "long_scalar_end", 8)
assert actual == expected_long, f"wrong signal snapshots for long scalar run: {actual}"

expected_pair = [tuple(range(2, 2 + k)) for k in range(1, 6)] + [tuple(range(2, 8))]
actual = fp_snapshots("long_pair_start", "long_pair_end", 0)
assert actual == expected_pair, f"wrong signal snapshots for long two-lane run: {actual}"


# Wave A assertions: CFG NZCV liveness, ext/sh compare fusion, leaf ret, .4s direct lane write, V upper-zero elision.
for name in ("cmp_uxtb", "cmp_sxth", "cmp_lsl", "tst_imm", "cfg_far_cmp", "edge_stub_cmp", "leaf_cmp"):
    assert not uses_nzcv_write(f"{name}_start", f"{name}_end"), f"{name} needlessly materialized NZCV"

assert not uses_vector_stage("vec4s_add_start", "vec4s_add_end"), ".4s d==n needlessly used state->stage"
assert not uses_vector_stage("vec2s_idx_start", "vec2s_idx_end"), "indexed .2s d==m needlessly used state->stage"
vzero_asm = emitted("vzero_elide_before", "vzero_elide_end")
assert len(re.findall(r"\bsd\s+zero,296\(s0\)", vzero_asm)) == 1, f"expected 1 upper-zero store, got:\n{vzero_asm}"
assert len(re.findall(r"\bsw\s+zero,292\(s0\)", vzero_asm)) == 1, f"expected 1 hi32-zero store, got:\n{vzero_asm}"

# Wave C assertions: two-operand fcmp+b.cc / fcmp+fcsel fusion and extended FP run.
for name in ("fcmp_mi", "fcmp_gt", "fcmp_fcsel"):
    assert not uses_nzcv_write(f"{name}_start", f"{name}_end"), f"{name} needlessly materialized NZCV"

ext_asm = emitted("ext_fp_run_start", "ext_fp_run_end")
# Only the 2 guest memory flw loads from [x9] + 1 state load for s0; zero state->v reloads for s1/s2/s3.
assert len(re.findall(r"\bflw\s+f[a-z0-9]+,\d+\(s0\)", ext_asm)) == 1, f"ext_fp_run reloaded cached FP regs from state:\n{ext_asm}"
# Verify edge_stub_cmp_start emits a deferred stub jump (auipc+jalr or jal) without inline NZCV write.
edge_asm = emitted("edge_stub_cmp_start", "edge_stub_cmp_end")
assert re.search(r"\b(?:jalr?|jr)\b", edge_asm), f"edge_stub_cmp missing deferred stub jump:\n{edge_asm}"

# Static fallback for unaligned SIMD q displacements must emit bytewise slow paths.
unaligned_asm = emitted("unaligned_q_start", "unaligned_q_end")
assert re.search(r"\bsb\b", unaligned_asm), f"unaligned q store lacks byte fallback:\n{unaligned_asm}"
assert re.search(r"\blbu\b", unaligned_asm), f"unaligned q load lacks byte fallback:\n{unaligned_asm}"
