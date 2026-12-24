"""CLI entrypoint for single-source-of-truth generation and drift checking."""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

from .emit import check_artifacts, write_artifacts
from .model import check_invariants, load_model


def main(argv: list[str] | None = None) -> int:
    repo = Path(__file__).resolve().parents[2]
    parser = argparse.ArgumentParser(
        description="Validate single-source spec and emit derived artifacts."
    )
    parser.add_argument("--spec", type=Path, default=repo / "config/minisys.yaml")
    parser.add_argument("--schema", type=Path, default=repo / "config/schema.json")
    parser.add_argument("--out", type=Path, default=None)
    parser.add_argument(
        "--check",
        action="store_true",
        help="Verify generated outputs match spec without writing",
    )
    args = parser.parse_args(argv)

    try:
        model = load_model(args.spec, args.schema, repo)
    except Exception as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2

    violations = check_invariants(model)
    if violations:
        print("ERROR: Invariant check failed:", file=sys.stderr)
        for v in violations:
            print(f"  - {v}", file=sys.stderr)
        return 3

    out_dir = args.out if args.out is not None else (repo / "build/gen" / model.profile)
    if args.check:
        drift = check_artifacts(model, out_dir)
        if drift:
            print("ERROR: Drift check failed:", file=sys.stderr)
            for item in drift:
                print(f"  - {item}", file=sys.stderr)
            return 4
        print(f"PASS: {model.profile} ({model.spec_sha256[:12]}) matches {out_dir}")
        return 0

    manifest = write_artifacts(model, out_dir)
    print(
        f"EMITTED: {model.profile} ({manifest['spec_sha256'][:12]}) -> {out_dir} ({len(manifest['artifacts'])} files)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
