"""Translate the pinned server in a private temporary directory. Never run the game."""

import hashlib
import json
import os
import re
import shutil
import struct
import subprocess
import tarfile
import tempfile
from pathlib import Path

root = Path(__file__).resolve().parents[1]
archive = root / "assets/factorio/factorio-headless_linux-arm64_2.1.24.tar.xz"
compiler = root / "build/aot/aot"
flags = ["--register-cache", "--eager-flags"]


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


def measure_map(path, offset):
    # 64 entries per block: base, exception offset, bitmap, signed halfword deltas.
    with path.open("rb") as stream:
        stream.seek(offset)
        table = stream.read()
    blocks, tail = divmod(len(table), 256)
    exceptions = 0
    for start in range(0, blocks * 256, 256):
        words = struct.unpack_from("<64I", table, start)
        base = sorted(words)[32]
        if base & 1:
            raise ValueError("Odd PC")
        exceptions += sum(
            not (-65536 <= word - base <= 65534) or (word & 1) for word in words
        )
    return dict(
        blocks=blocks,
        exceptions=exceptions,
        tail_bytes=tail,
        estimated_bytes=144 * blocks + 4 * exceptions + tail,
    )


def probe(d):
    if (
        digest(archive)
        != "141bd7aaa199fcf7e223dcaca8877aec1d6deaa9c4ac03b7a8c60ef37b6afb98"
    ):
        raise ValueError(
            "Unexpected archive. Review the new input before updating the pin."
        )
    elf = d / "server"
    with tarfile.open(archive, "r|xz") as tar:
        for item in tar:
            if item.name == "factorio/bin/arm64/factorio" and item.isfile():
                with elf.open("xb") as out:
                    shutil.copyfileobj(tar.extractfile(item), out)
                break

    def readelf(*args):
        return subprocess.check_output(
            ["readelf", "-W", *args, elf], text=True, env=dict(os.environ, LC_ALL="C")
        )

    headers = readelf("-h", "-l", "-d")
    if "AArch64" not in headers:
        raise ValueError("Expected an AArch64 executable")
    imports = sorted(
        {
            line.split()[7]
            for line in readelf("--dyn-syms").splitlines()
            if " UND " in line and len(line.split()) > 7
        }
    )
    result = subprocess.run(
        [compiler, "pie", elf, d, *flags],
        cwd=d,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    print(result.stdout)
    if result.returncode or not re.search(
        r"\b0 untranslated instruction sites", result.stdout
    ):
        raise RuntimeError("Incomplete translation")
    info = struct.unpack_from("<19Q", (d / "pie-info.bin").read_bytes())
    count, offset, rx = info[1:4]
    code = d / "pie-code.bin"
    names = re.findall(
        r'^\.Limport\d+: .asciz "(.*)"', (d / "pie-image.S").read_text(), re.M
    )
    if len(names) != info[17] or code.stat().st_size != rx or rx - offset != 4 * count:
        raise ValueError("PC table or import count mismatch")
    data = dict(
        archive_sha256=digest(archive),
        elf_sha256=digest(elf),
        elf_bytes=elf.stat().st_size,
        flags=flags,
        imports=len(names),
        guest_bytes=[p.stat().st_size for p in sorted(d.glob(".guest*.bin"))],
        rx_bytes=rx,
        code_bytes=offset,
        map_bytes=rx - offset,
        pc_count=count,
        tls_bytes=info[13],
        hot_bytes=info[18],
        rx_sha256=digest(code),
        map_experiment=measure_map(code, offset),
    )
    return {
        "headless-imports.txt": "\n".join(imports) + "\n",
        "aot-imports.txt": "\n".join(names) + "\n",
        "elf.txt": headers,
        "translation.txt": result.stdout,
        "headless.json": json.dumps(data, indent=2) + "\n",
    }


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir=compiler.parents[1]) as temp:
        outputs = probe(Path(temp))
    dest = root / "build/probe"
    dest.mkdir(exist_ok=True)
    for filename, content in outputs.items():
        (dest / filename).write_text(content)
    print(outputs["headless.json"])
