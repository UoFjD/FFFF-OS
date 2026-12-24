#!/usr/bin/env python3
"""Single-source native ABI generator and source-drift checker for FFFF-OS.

The authoritative description is ``abi/ffff_abi.json``. This script uses only the Python
standard library (no network, no third-party packages) and can:

* validate the ABI description (unique/frozen numbering, flags, capabilities, struct layouts);
* check that the kernel and user sources actually import the generated artifacts and do not
  keep duplicate hand-written ABI constants/structures;
* deterministically emit a kernel Rust constants/struct file, a user Rust binding, and a C
  header.

Generated artifacts are build outputs and are intentionally not committed.  The kernel consumes
``ffff_abi.rs`` from ``OUT_DIR`` (via ``os/build.rs`` -> ``os/src/errno.rs``), the user runtime
consumes ``ffff_abi_user.rs`` through ``FFFF_ABI_DIR`` and the user SDK consumes ``ffff_abi.h``.
"""

from __future__ import annotations

import argparse
import ast
import hashlib
import json
import re
import sys
from pathlib import Path
from typing import Any

REPO = Path(__file__).resolve().parents[1]
DEFAULT_ABI = REPO / "abi/ffff_abi.json"
DEFAULT_OUT = REPO / "build/abi_gen"
ARTIFACT_NAMES = ("ffff_abi.rs", "ffff_abi_user.rs", "ffff_abi.h")

ALLOWED_GROUPS = {"task", "vm", "fs", "net", "signal", "time", "system"}
ALLOWED_FLAG_GROUPS = {
    "prot",
    "map",
    "open",
    "poll",
    "fcntl",
    "signal",
    "spawn",
    "wait",
    "stat",
}
PRIMITIVE_LAYOUT = {
    "u8": (1, 1),
    "i8": (1, 1),
    "u16": (2, 2),
    "i16": (2, 2),
    "u32": (4, 4),
    "i32": (4, 4),
    "f32": (4, 4),
    "u64": (8, 8),
    "i64": (8, 8),
    "f64": (8, 8),
    "usize": (8, 8),
    "isize": (8, 8),
    "u128": (16, 16),
    "i128": (16, 16),
}
C_TYPES = {
    "u8": "uint8_t",
    "i8": "int8_t",
    "u16": "uint16_t",
    "i16": "int16_t",
    "u32": "uint32_t",
    "i32": "int32_t",
    "f32": "float",
    "u64": "uint64_t",
    "i64": "int64_t",
    "f64": "double",
    "usize": "uint64_t",
    "isize": "int64_t",
    "u128": "__uint128_t",
    "i128": "__int128_t",
}
FLAG_RUST_TYPES = {"u8", "u16", "u32", "u64", "usize"}
ARRAY_TYPE_RE = re.compile(r"^\[\s*([A-Za-z0-9_]+)\s*;\s*(\d+)\s*\]$")


def normalize_type(text: str) -> str:
    text = text.strip()
    match = ARRAY_TYPE_RE.match(text)
    if match:
        return f"[{match.group(1)}; {int(match.group(2))}]"
    return re.sub(r"\s+", "", text)


def type_layout(type_text: str, *, where: str) -> tuple[int, int]:
    norm = normalize_type(type_text)
    if norm in PRIMITIVE_LAYOUT:
        return PRIMITIVE_LAYOUT[norm]
    match = ARRAY_TYPE_RE.match(norm)
    if match:
        elem = match.group(1)
        count = int(match.group(2))
        if elem not in PRIMITIVE_LAYOUT:
            raise ValueError(f"{where}: unsupported array element type {elem!r}")
        if count <= 0:
            raise ValueError(f"{where}: array length must be positive")
        esize, ealign = PRIMITIVE_LAYOUT[elem]
        return esize * count, ealign
    raise ValueError(f"{where}: unsupported ABI field type {type_text!r}")


def compute_layout(
    fields: list[dict[str, Any]], *, where: str
) -> tuple[list[int], int, int]:
    offsets: list[int] = []
    offset = 0
    max_align = 1
    for field in fields:
        size, align = type_layout(field["type"], where=f"{where}.{field['name']}")
        max_align = max(max_align, align)
        offset = (offset + align - 1) & ~(align - 1)
        offsets.append(offset)
        offset += size
    size = (offset + max_align - 1) & ~(max_align - 1)
    return offsets, size, max_align


def _check_unique(values: list[str], what: str, errors: list[str]) -> None:
    seen: set[str] = set()
    for value in values:
        if value in seen:
            errors.append(f"{what}: duplicate name {value}")
        seen.add(value)


def validate_model(abi: dict[str, Any]) -> list[str]:
    """Return every structural/freeze invariant violation in an ABI description."""
    errors: list[str] = []
    if not isinstance(abi, dict):
        return ["ABI source must be a JSON object"]
    version = abi.get("abi_version")
    if not isinstance(version, int) or isinstance(version, bool) or version < 1:
        errors.append("abi_version must be a positive integer")
    if not isinstance(abi.get("name"), str) or not abi.get("name"):
        errors.append("name must be a non-empty string")
    if not isinstance(abi.get("status"), str) or not abi.get("status"):
        errors.append("status must be a non-empty string")

    syscalls = abi.get("syscalls")
    if not isinstance(syscalls, list) or not syscalls:
        errors.append("syscalls must be a non-empty list")
        syscalls = []
    _check_unique(
        [str(e.get("name")) for e in syscalls if isinstance(e, dict)],
        "syscalls",
        errors,
    )
    seen_numbers: dict[int, str] = {}
    for i, entry in enumerate(syscalls):
        where = f"syscalls[{i}]"
        if not isinstance(entry, dict):
            errors.append(f"{where}: entry must be an object")
            continue
        name = entry.get("name")
        number = entry.get("number")
        group = entry.get("group")
        if not isinstance(name, str) or not re.fullmatch(r"SYS_[A-Z0-9_]+", name):
            errors.append(f"{where}: invalid syscall name {name!r}")
        if (
            not isinstance(number, int)
            or isinstance(number, bool)
            or not (1 <= number <= 4095)
        ):
            errors.append(f"{where}: syscall number must be in 1..=4095")
        else:
            if number in seen_numbers:
                errors.append(
                    f"{where}: duplicate syscall number {number} ({name} and {seen_numbers[number]})"
                )
            seen_numbers[number] = str(name)
        if group not in ALLOWED_GROUPS:
            errors.append(
                f"{where}: invalid group {group!r} (allowed: {sorted(ALLOWED_GROUPS)})"
            )

    errs = abi.get("errors")
    if not isinstance(errs, list) or not errs:
        errors.append("errors must be a non-empty list")
        errs = []
    _check_unique(
        [str(e.get("name")) for e in errs if isinstance(e, dict)], "errors", errors
    )
    seen_codes: dict[int, str] = {}
    for i, entry in enumerate(errs):
        where = f"errors[{i}]"
        if not isinstance(entry, dict):
            errors.append(f"{where}: entry must be an object")
            continue
        name = entry.get("name")
        code = entry.get("code")
        if not isinstance(name, str) or not re.fullmatch(r"E[A-Z0-9_]+", name):
            errors.append(f"{where}: invalid error name {name!r}")
        if (
            not isinstance(code, int)
            or isinstance(code, bool)
            or not (1 <= code <= 4095)
        ):
            errors.append(f"{where}: error code must be in 1..=4095")
        else:
            if code in seen_codes:
                errors.append(
                    f"{where}: duplicate error code {code} ({name} and {seen_codes[code]})"
                )
            seen_codes[code] = str(name)

    flags = abi.get("flags")
    flag_names: list[str] = []
    if not isinstance(flags, dict):
        errors.append("flags must be an object")
        flags = {}
    for group, entries in flags.items():
        if group not in ALLOWED_FLAG_GROUPS:
            errors.append(
                f"flags.{group}: unknown flag group (allowed: {sorted(ALLOWED_FLAG_GROUPS)})"
            )
        if not isinstance(entries, list) or not entries:
            errors.append(f"flags.{group}: expected a non-empty list")
            continue
        for i, entry in enumerate(entries):
            where = f"flags.{group}[{i}]"
            if not isinstance(entry, dict):
                errors.append(f"{where}: entry must be an object")
                continue
            name = entry.get("name")
            ftype = entry.get("type")
            value = entry.get("value")
            if not isinstance(name, str) or not re.fullmatch(r"[A-Z][A-Z0-9_]*", name):
                errors.append(f"{where}: invalid flag name {name!r}")
            else:
                flag_names.append(name)
            if ftype not in FLAG_RUST_TYPES:
                errors.append(f"{where}: invalid flag type {ftype!r}")
            if not isinstance(value, int) or isinstance(value, bool) or value < 0:
                errors.append(f"{where}: flag value must be a non-negative integer")
            elif ftype in FLAG_RUST_TYPES and value >= (
                1 << (8 * {"u8": 1, "u16": 2, "u32": 4, "u64": 8, "usize": 8}[ftype])
            ):
                errors.append(f"{where}: value {value} does not fit {ftype}")
    _check_unique(flag_names, "flags", errors)

    caps = abi.get("capabilities")
    cap_names: list[str] = []
    if not isinstance(caps, list) or not caps:
        errors.append("capabilities must be a non-empty list")
        caps = []
    seen_bits: dict[int, str] = {}
    for i, entry in enumerate(caps):
        where = f"capabilities[{i}]"
        if not isinstance(entry, dict):
            errors.append(f"{where}: entry must be an object")
            continue
        name = entry.get("name")
        bit = entry.get("bit")
        if not isinstance(name, str) or not re.fullmatch(r"CAP_[A-Z0-9_]+", name):
            errors.append(f"{where}: invalid capability name {name!r}")
        else:
            cap_names.append(name)
        if not isinstance(bit, int) or isinstance(bit, bool) or not (0 <= bit <= 63):
            errors.append(f"{where}: capability bit must be in 0..=63")
        else:
            if bit in seen_bits:
                errors.append(
                    f"{where}: duplicate capability bit {bit} ({name} and {seen_bits[bit]})"
                )
            seen_bits[bit] = str(name)

    structs = abi.get("structs")
    if not isinstance(structs, list) or not structs:
        errors.append("structs must be a non-empty list")
        structs = []
    struct_names: list[str] = []
    for i, entry in enumerate(structs):
        where = f"structs[{i}]"
        if not isinstance(entry, dict):
            errors.append(f"{where}: entry must be an object")
            continue
        name = entry.get("name")
        if not isinstance(name, str) or not re.fullmatch(r"[A-Z][A-Za-z0-9_]*", name):
            errors.append(f"{where}: invalid struct name {name!r}")
        else:
            struct_names.append(name)
        source = entry.get("source")
        if not isinstance(source, str) or not source.endswith(".rs"):
            errors.append(f"{where}: source must be a .rs path")
        fields = entry.get("fields")
        if not isinstance(fields, list) or not fields:
            errors.append(f"{where}: fields must be a non-empty list")
            continue
        field_names: list[str] = []
        for j, field in enumerate(fields):
            fwhere = f"{where}.fields[{j}]"
            if not isinstance(field, dict):
                errors.append(f"{fwhere}: field must be an object")
                continue
            fname = field.get("name")
            if not isinstance(fname, str) or not re.fullmatch(
                r"_?[a-z][a-z0-9_]*", fname
            ):
                errors.append(f"{fwhere}: invalid field name {fname!r}")
            else:
                field_names.append(fname)
            try:
                type_layout(field.get("type", ""), where=fwhere)
            except ValueError as exc:
                errors.append(str(exc))
        _check_unique(field_names, f"{where}.fields", errors)
        try:
            _, calc_size, calc_align = compute_layout(fields, where=where)
        except ValueError:
            continue
        if entry.get("size") != calc_size:
            errors.append(
                f"{where}: declared size {entry.get('size')!r} != computed {calc_size}"
            )
        if entry.get("align") != calc_align:
            errors.append(
                f"{where}: declared align {entry.get('align')!r} != computed {calc_align}"
            )

    _check_unique(struct_names, "structs", errors)
    all_consts = (
        [str(e.get("name")) for e in syscalls if isinstance(e, dict)]
        + [str(e.get("name")) for e in errs if isinstance(e, dict)]
        + flag_names
        + cap_names
    )
    _check_unique(all_consts, "generated constants", errors)
    return errors


def load_abi(path: Path) -> tuple[dict[str, Any], str]:
    data = path.read_bytes()
    abi = json.loads(data.decode("utf-8"))
    return abi, hashlib.sha256(data).hexdigest()


def _eval_int_expr(expr: str) -> int:
    expr = expr.strip()
    tree = ast.parse(expr, mode="eval")

    def eval_node(node: ast.AST) -> int:
        if isinstance(node, ast.Expression):
            return eval_node(node.body)
        if (
            isinstance(node, ast.Constant)
            and isinstance(node.value, int)
            and not isinstance(node.value, bool)
        ):
            return int(node.value)
        if isinstance(node, ast.UnaryOp) and isinstance(node.op, (ast.USub, ast.UAdd)):
            val = eval_node(node.operand)
            return -val if isinstance(node.op, ast.USub) else val
        if isinstance(node, ast.BinOp) and isinstance(
            node.op,
            (ast.Add, ast.Sub, ast.Mult, ast.LShift, ast.RShift, ast.BitOr, ast.BitAnd),
        ):
            left = eval_node(node.left)
            right = eval_node(node.right)
            if isinstance(node.op, ast.Add):
                return left + right
            if isinstance(node.op, ast.Sub):
                return left - right
            if isinstance(node.op, ast.Mult):
                return left * right
            if isinstance(node.op, ast.LShift):
                return left << right
            if isinstance(node.op, ast.RShift):
                return left >> right
            if isinstance(node.op, ast.BitOr):
                return left | right
            return left & right
        raise ValueError(f"unsupported integer expression: {expr!r}")

    return eval_node(tree)


CONST_RE = re.compile(
    r"(?m)^\s*pub\s+const\s+([A-Z][A-Z0-9_]*)\s*:\s*([A-Za-z0-9_]+)\s*=\s*([^;]+);"
)
STRUCT_RE = re.compile(
    r"((?:#\[[^\]\n]*\]\s*)*)pub\s+struct\s+([A-Za-z_][A-Za-z0-9_]*)\s*\{(.*?)\}",
    re.S,
)
FIELD_RE = re.compile(r"pub\s+([A-Za-z_][A-Za-z0-9_]*)\s*:\s*([^,\n]+)\s*,")


def parse_rust_consts(
    text: str, *, where: str
) -> tuple[list[tuple[str, str, int]], list[str]]:
    out: list[tuple[str, str, int]] = []
    errors: list[str] = []
    for match in CONST_RE.finditer(text):
        name, rtype, expr = match.group(1), match.group(2), match.group(3)
        try:
            value = _eval_int_expr(expr)
        except Exception as exc:
            errors.append(f"{where}: cannot evaluate const {name}: {exc}")
            continue
        out.append((name, rtype, value))
    return out, errors


def parse_rust_structs(
    text: str, *, where: str
) -> tuple[dict[str, dict[str, Any]], list[str]]:
    out: dict[str, dict[str, Any]] = {}
    errors: list[str] = []
    for match in STRUCT_RE.finditer(text):
        attrs, name, body = match.group(1), match.group(2), match.group(3)
        fields: list[tuple[str, str]] = []
        for fm in FIELD_RE.finditer(body):
            fields.append((fm.group(1), normalize_type(fm.group(2))))
        if name in out:
            errors.append(f"{where}: duplicate pub struct {name}")
        out[name] = {
            "fields": fields,
            "repr_c": bool(re.search(r"#\[\s*repr\s*\(\s*C\s*\)\s*\]", attrs)),
        }
    return out, errors


def _compare_const_map(
    errors: list[str],
    *,
    label: str,
    expected: dict[str, int],
    actual: dict[str, int],
    exact: bool,
) -> None:
    for name, value in expected.items():
        if name not in actual:
            if exact:
                errors.append(f"{label}: missing constant {name} (expected {value})")
        elif actual[name] != value:
            errors.append(f"{label}: {name}={actual[name]} but ABI source says {value}")
    for name, value in actual.items():
        if name not in expected:
            errors.append(
                f"{label}: extra constant {name}={value} is not in ABI source"
            )


def _check_struct_match(
    errors: list[str],
    *,
    label: str,
    name: str,
    expected_fields: list[dict[str, Any]],
    parsed: dict[str, Any],
) -> None:
    if not parsed["repr_c"]:
        errors.append(f"{label}: {name} is missing #[repr(C)]")
    expected = [(f["name"], normalize_type(f["type"])) for f in expected_fields]
    if parsed["fields"] != expected:
        errors.append(
            f"{label}: {name} fields {parsed['fields']} != ABI source {expected}"
        )


def check_source_drift(abi: dict[str, Any], repo_root: Path = REPO) -> list[str]:
    """Check that kernel/user sources consume the generated ABI instead of hand copies."""
    errors: list[str] = []
    root = Path(repo_root)
    abi_syscalls = {e["name"] for e in abi.get("syscalls", [])}
    abi_errors = {e["name"] for e in abi.get("errors", [])}
    abi_flags = {
        e["name"] for entries in abi.get("flags", {}).values() for e in entries
    }
    abi_caps = {e["name"] for e in abi.get("capabilities", [])} | {
        "CAP_NONE",
        "CAP_ALL",
    }
    hand_const_names = abi_syscalls | abi_errors | abi_flags | abi_caps
    abi_struct_names = {s["name"] for s in abi.get("structs", [])}
    abi_user_struct_names = {
        s.get("user_name", s["name"]) for s in abi.get("structs", [])
    }

    def check_no_hand_consts(label: str, text: str, *, forbidden: set[str]) -> None:
        consts, parse_errs = parse_rust_consts(text, where=label)
        errors.extend(parse_errs)
        seen: set[str] = set()
        for name, _, _ in consts:
            if name in forbidden and name not in seen:
                seen.add(name)
                errors.append(
                    f"{label}: hand-written ABI constant {name} must be removed "
                    f"(consume the generated single-source artifact)"
                )

    def check_no_hand_structs(label: str, text: str, *, forbidden: set[str]) -> None:
        structs, parse_errs = parse_rust_structs(text, where=label)
        errors.extend(parse_errs)
        for name in structs:
            if name in forbidden:
                errors.append(
                    f"{label}: hand-written ABI struct {name} must be removed "
                    f"(consume the generated single-source artifact)"
                )

    # --- os/src/errno.rs: the crate-wide generated ABI include ----------------------------
    errno_path = root / "os/src/errno.rs"
    try:
        errno_text = errno_path.read_text(encoding="utf-8")
    except OSError as exc:
        return [f"cannot read {errno_path}: {exc}"]
    kernel_include = 'include!(concat!(env!("OUT_DIR"), "/ffff_abi.rs"));'
    if kernel_include not in errno_text:
        errors.append(
            f"os/src/errno.rs: missing generated ABI include `{kernel_include}`"
        )
    check_no_hand_consts("os/src/errno.rs", errno_text, forbidden=hand_const_names)
    check_no_hand_structs("os/src/errno.rs", errno_text, forbidden=abi_struct_names)

    # --- os/build.rs: invokes the generator into OUT_DIR ----------------------------------
    build_rs_path = root / "os/build.rs"
    try:
        build_rs_text = build_rs_path.read_text(encoding="utf-8")
    except OSError as exc:
        return errors + [f"cannot read {build_rs_path}: {exc}"]
    if (
        'repo.join("tools/abi_gen.py")' not in build_rs_text
        or "ffff_abi.rs" not in build_rs_text
    ):
        errors.append(
            "os/build.rs: must invoke tools/abi_gen.py and consume OUT_DIR/ffff_abi.rs"
        )

    # --- os/src/fs/mod.rs: FileStat re-export + open_flags re-export ----------------------
    fs_path = root / "os/src/fs/mod.rs"
    try:
        fs_text = fs_path.read_text(encoding="utf-8")
    except OSError as exc:
        return errors + [f"cannot read {fs_path}: {exc}"]
    if "pub use crate::errno::FileStat;" not in fs_text:
        errors.append("os/src/fs/mod.rs: must re-export FileStat from crate::errno")
    if "FileStatEx" not in fs_text or "crate::errno::FileStatEx" not in fs_text:
        errors.append("os/src/fs/mod.rs: must re-export FileStatEx from crate::errno")
    open_block_match = re.search(r"pub\s+mod\s+open_flags\s*\{(.*?)\n\}", fs_text, re.S)
    if not open_block_match:
        errors.append("os/src/fs/mod.rs: cannot find pub mod open_flags { ... }")
    else:
        block = open_block_match.group(1)
        if "pub use crate::errno::" not in block:
            errors.append(
                "os/src/fs/mod.rs::open_flags: must re-export O_* from crate::errno"
            )
        open_consts, parse_errs = parse_rust_consts(
            block, where="os/src/fs/mod.rs::open_flags"
        )
        errors.extend(parse_errs)
        for name, _, _ in open_consts:
            errors.append(
                f"os/src/fs/mod.rs::open_flags: hand-written constant {name} must be removed"
            )
        exported = set(re.findall(r"\b(O_[A-Z0-9_]+)\b", block))
        expected_open = {e["name"] for e in abi.get("flags", {}).get("open", [])}
        for missing in sorted(expected_open - exported):
            errors.append(
                f"os/src/fs/mod.rs::open_flags: missing generated re-export {missing}"
            )
        for extra in sorted(exported - expected_open):
            errors.append(
                f"os/src/fs/mod.rs::open_flags: unexpected open flag {extra} not in ABI source"
            )
    check_no_hand_structs("os/src/fs/mod.rs", fs_text, forbidden=abi_struct_names)

    # --- os/src/syscall.rs: consumes generated constants/structs via crate::errno ---------
    syscall_path = root / "os/src/syscall.rs"
    try:
        syscall_text = syscall_path.read_text(encoding="utf-8")
    except OSError as exc:
        return errors + [f"cannot read {syscall_path}: {exc}"]
    if "use crate::errno::*;" not in syscall_text:
        errors.append(
            "os/src/syscall.rs: must import generated ABI via `use crate::errno::*;`"
        )
    check_no_hand_consts("os/src/syscall.rs", syscall_text, forbidden=hand_const_names)
    check_no_hand_structs("os/src/syscall.rs", syscall_text, forbidden=abi_struct_names)

    # --- user/libffff.rs: consumes generated user binding via FFFF_ABI_DIR ----------------
    user_path = root / "user/libffff.rs"
    try:
        user_text = user_path.read_text(encoding="utf-8")
    except OSError as exc:
        return errors + [f"cannot read {user_path}: {exc}"]
    user_include = 'include!(concat!(env!("FFFF_ABI_DIR"), "/ffff_abi_user.rs"));'
    if user_include not in user_text:
        errors.append(
            f"user/libffff.rs: missing generated user ABI include `{user_include}`"
        )
    check_no_hand_consts("user/libffff.rs", user_text, forbidden=hand_const_names)
    check_no_hand_structs(
        "user/libffff.rs", user_text, forbidden=abi_struct_names | abi_user_struct_names
    )

    # --- optional: userland SDK already consumes the generated binding/header --------------
    sdk_lib = root / "tools/userland-sdk/rust/libffff.rs"
    if sdk_lib.is_file():
        sdk_text = sdk_lib.read_text(encoding="utf-8")
        if (
            'include!(concat!(env!("FFFF_SDK_ABI_DIR"), "/ffff_abi_user.rs"));'
            not in sdk_text
        ):
            errors.append(
                "tools/userland-sdk/rust/libffff.rs: missing generated user ABI include"
            )
    return errors


def _header_comment(abi_sha: str) -> list[str]:
    return [
        f"// @generated by tools/abi_gen.py from abi/ffff_abi.json (sha256:{abi_sha})",
        "// Do not edit by hand; edit abi/ffff_abi.json and regenerate (see abi/ffff_abi.json).",
        "",
    ]


def _sorted_syscalls(abi: dict[str, Any]) -> list[dict[str, Any]]:
    return sorted(abi["syscalls"], key=lambda e: (e["number"], e["name"]))


def _sorted_errors(abi: dict[str, Any]) -> list[dict[str, Any]]:
    return sorted(abi["errors"], key=lambda e: (e["code"], e["name"]))


def _sorted_flags(abi: dict[str, Any]) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    for group in sorted(abi["flags"]):
        out.extend(sorted(abi["flags"][group], key=lambda e: e["name"]))
    return out


def _sorted_caps(abi: dict[str, Any]) -> list[dict[str, Any]]:
    return sorted(abi["capabilities"], key=lambda e: (e["bit"], e["name"]))


def _sorted_structs(abi: dict[str, Any]) -> list[dict[str, Any]]:
    return sorted(abi["structs"], key=lambda s: s["name"])


def _cap_all_value(abi: dict[str, Any]) -> int:
    value = 0
    for entry in abi["capabilities"]:
        value |= 1 << entry["bit"]
    return value


def _emit_struct_rs(
    abi: dict[str, Any], struct: dict[str, Any], lines: list[str]
) -> None:
    offsets, size, align = compute_layout(
        struct["fields"], where=f"struct {struct['name']}"
    )
    lines.extend(
        [
            "#[repr(C)]",
            "#[derive(Clone, Copy, Debug, PartialEq, Eq)]",
            f"pub struct {struct['name']} {{",
        ]
    )
    for field in struct["fields"]:
        lines.append(f"    pub {field['name']}: {normalize_type(field['type'])},")
    lines.append("}")
    lines.append(
        f"const _: () = assert!(core::mem::size_of::<{struct['name']}>() == {size});"
    )
    lines.append(
        f"const _: () = assert!(core::mem::align_of::<{struct['name']}>() == {align});"
    )
    for field, offset in zip(struct["fields"], offsets):
        lines.append(
            f"const _: () = assert!(core::mem::offset_of!({struct['name']}, {field['name']}) == {offset});"
        )
    lines.append("")


def emit_kernel_rust(abi: dict[str, Any], abi_sha: str) -> str:
    lines = _header_comment(abi_sha)
    lines.append("// Kernel / no_std constants and ABI struct definitions.")
    lines.append("")
    lines.append(f"pub const ABI_VERSION: u32 = {abi['abi_version']};")
    lines.append("")
    lines.append("// Syscall numbers (`a7`).")
    for entry in _sorted_syscalls(abi):
        lines.append(f"pub const {entry['name']}: usize = {entry['number']};")
    lines.append("")
    lines.append("// Error numbers; syscalls return negative values (`-errno`).")
    for entry in _sorted_errors(abi):
        lines.append(f"pub const {entry['name']}: i32 = {entry['code']};")
    lines.append("")
    lines.append("// ABI flag bits.")
    for entry in _sorted_flags(abi):
        lines.append(f"pub const {entry['name']}: {entry['type']} = {entry['value']};")
    lines.append("")
    lines.append(
        "// Capability bits (per-process mask; default CAP_ALL, checked at syscall entry)."
    )
    for entry in _sorted_caps(abi):
        lines.append(f"pub const {entry['name']}: u64 = 1 << {entry['bit']};")
    lines.append("pub const CAP_NONE: u64 = 0;")
    lines.append(f"pub const CAP_ALL: u64 = {_cap_all_value(abi)};")
    lines.append("")
    lines.append("// #[repr(C)] ABI struct layouts.")
    for struct in _sorted_structs(abi):
        _emit_struct_rs(abi, struct, lines)
    return "\n".join(lines).rstrip() + "\n"


def emit_user_rust(abi: dict[str, Any], abi_sha: str) -> str:
    lines = _header_comment(abi_sha)
    lines.append(
        "// User-space Rust binding skeleton (`user/libffff.rs` replacement source for later integration)."
    )
    lines.append("// Errors keep the user-side negative-isize convention.")
    lines.append("")
    lines.append(f"pub const ABI_VERSION: u32 = {abi['abi_version']};")
    lines.append("")
    for entry in _sorted_syscalls(abi):
        lines.append(f"pub const {entry['name']}: usize = {entry['number']};")
    lines.append("")
    for entry in _sorted_errors(abi):
        lines.append(f"pub const {entry['name']}: isize = -{entry['code']};")
    lines.append("")
    for entry in _sorted_flags(abi):
        lines.append(f"pub const {entry['name']}: {entry['type']} = {entry['value']};")
    lines.append("")
    for entry in _sorted_caps(abi):
        lines.append(f"pub const {entry['name']}: u64 = 1 << {entry['bit']};")
    lines.append("pub const CAP_NONE: u64 = 0;")
    lines.append(f"pub const CAP_ALL: u64 = {_cap_all_value(abi)};")
    lines.append("")
    for struct in _sorted_structs(abi):
        _emit_struct_rs(abi, struct, lines)
        user_name = struct.get("user_name")
        if user_name and user_name != struct["name"]:
            lines.append(f"pub type {user_name} = {struct['name']};")
            lines.append("")
    return "\n".join(lines).rstrip() + "\n"


def _c_field_decl(field: dict[str, Any]) -> str:
    t = normalize_type(field["type"])
    match = ARRAY_TYPE_RE.match(t)
    if match:
        elem, count = match.group(1), int(match.group(2))
        return f"{C_TYPES[elem]} {field['name']}[{count}];"
    return f"{C_TYPES[t]} {field['name']};"


def emit_c_header(abi: dict[str, Any], abi_sha: str) -> str:
    lines = [
        f"/* @generated by tools/abi_gen.py from abi/ffff_abi.json (sha256:{abi_sha})",
        " * Do not edit by hand; edit abi/ffff_abi.json and regenerate (see abi/ffff_abi.json).",
        " * User SDK C binding skeleton. Syscalls return negative error numbers (-errno).",
        " */",
        "#ifndef FFFF_ABI_H",
        "#define FFFF_ABI_H",
        "#include <stdint.h>",
        "",
        f"#define FFFF_ABI_VERSION {abi['abi_version']}u",
        "",
        "/* Syscall numbers (a7). */",
    ]
    for entry in _sorted_syscalls(abi):
        lines.append(f"#define {entry['name']} {entry['number']}u")
    lines.extend(["", "/* Error numbers (syscalls return -errno). */"])
    for entry in _sorted_errors(abi):
        lines.append(f"#define {entry['name']} {entry['code']}")
    lines.extend(["", "/* ABI flag bits. */"])
    for entry in _sorted_flags(abi):
        ctype = C_TYPES[entry["type"]]
        lines.append(f"#define {entry['name']} (({ctype}){entry['value']}u)")
    lines.extend(
        [
            "",
            "/* Capability bits (per-process mask; default CAP_ALL, checked at syscall entry). */",
        ]
    )
    for entry in _sorted_caps(abi):
        lines.append(f"#define {entry['name']} (UINT64_C(1) << {entry['bit']})")
    lines.append("#define CAP_NONE (UINT64_C(0))")
    lines.append(f"#define CAP_ALL (UINT64_C(0x{_cap_all_value(abi):x}))")
    lines.extend(["", "/* #[repr(C)] ABI struct layouts. */"])
    aliases: list[tuple[str, str]] = []
    for struct in _sorted_structs(abi):
        lines.append(f"typedef struct {struct['name']} {{")
        for field in struct["fields"]:
            lines.append(f"    {_c_field_decl(field)}")
        lines.append(f"}} {struct['name']};")
        lines.append("")
        user_name = struct.get("user_name")
        if user_name and user_name != struct["name"]:
            aliases.append((user_name, struct["name"]))
    for user_name, canonical in sorted(aliases):
        lines.append(f"typedef {canonical} {user_name};")
    lines.extend(["", "#endif /* FFFF_ABI_H */"])
    return "\n".join(lines) + "\n"


def generate_artifacts(abi: dict[str, Any], abi_sha: str) -> dict[str, str]:
    return {
        "ffff_abi.rs": emit_kernel_rust(abi, abi_sha),
        "ffff_abi_user.rs": emit_user_rust(abi, abi_sha),
        "ffff_abi.h": emit_c_header(abi, abi_sha),
    }


def _print_errors(prefix: str, errors: list[str]) -> None:
    print(f"{prefix}:", file=sys.stderr)
    for item in errors:
        print(f"  - {item}", file=sys.stderr)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Validate and generate FFFF-OS native ABI bindings."
    )
    parser.add_argument("--abi", type=Path, default=DEFAULT_ABI, help="ABI JSON source")
    parser.add_argument(
        "--out", type=Path, default=DEFAULT_OUT, help="artifact output directory"
    )
    parser.add_argument(
        "--check-source",
        action="store_true",
        help="validate ABI description and check drift against current kernel/user sources only",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="validate, check sources, and verify existing --out artifacts match generated bytes",
    )
    args = parser.parse_args(argv)

    try:
        abi, abi_sha = load_abi(args.abi)
    except Exception as exc:
        print(f"ERROR: cannot load ABI source {args.abi}: {exc}", file=sys.stderr)
        return 2

    model_errors = validate_model(abi)
    if model_errors:
        _print_errors("ERROR: ABI model validation failed", model_errors)
        return 2

    drift = check_source_drift(abi, REPO)
    if drift:
        _print_errors("ERROR: ABI source drift detected", drift)
        return 3

    if args.check_source:
        print(
            f"PASS: ABI v{abi['abi_version']} ({abi_sha[:12]}) matches current kernel/user sources"
        )
        return 0

    artifacts = generate_artifacts(abi, abi_sha)
    if args.check:
        diff: list[str] = []
        for name in ARTIFACT_NAMES:
            path = args.out / name
            if not path.is_file():
                diff.append(f"missing generated artifact {path}")
                continue
            expected = artifacts[name].encode("utf-8")
            if path.read_bytes() != expected:
                diff.append(f"artifact drift: {path} differs from generated output")
        if diff:
            _print_errors("ERROR: generated ABI artifact drift", diff)
            return 4
        print(
            f"PASS: ABI v{abi['abi_version']} ({abi_sha[:12]}) artifacts in {args.out} are current"
        )
        return 0

    args.out.mkdir(parents=True, exist_ok=True)
    for name in ARTIFACT_NAMES:
        (args.out / name).write_text(artifacts[name], encoding="utf-8", newline="\n")
    print(
        f"EMITTED: ABI v{abi['abi_version']} ({abi_sha[:12]}) -> {args.out} "
        f"({len(ARTIFACT_NAMES)} artifacts)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
