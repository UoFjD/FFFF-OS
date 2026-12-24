"""Stage ordinary files and build the guest's restricted ext2 rev1 image."""

import subprocess
import tempfile
from dataclasses import dataclass
from pathlib import Path, PurePosixPath

from tools.nbd_cow import image_id

KIND_FILE = 1
KIND_DIR = 2


@dataclass(frozen=True)
class PackItem:
    rel_path: str
    kind: int
    mode: int
    data: bytes = b""


@dataclass(frozen=True)
class PackSummary:
    output: Path
    image_id_hex: str
    entry_count: int
    total_image_bytes: int


def normalize_rel_path(name):
    path = PurePosixPath(name)
    if (
        not path.parts
        or path.is_absolute()
        or ".." in path.parts
        or len(name.encode()) > 512
    ):
        raise ValueError(name)
    return str(path)


def collect_directory(root, prefix):
    if not root.is_dir() or root.is_symlink():
        raise ValueError(root)
    for item in sorted(root.rglob("*")):
        if item.is_symlink() or not (item.is_file() or item.is_dir()):
            raise ValueError(item)
        path = str(PurePosixPath(prefix) / item.relative_to(root))
        yield PackItem(
            path,
            KIND_DIR if item.is_dir() else KIND_FILE,
            item.stat().st_mode & 0o777,
            b"" if item.is_dir() else item.read_bytes(),
        )


def build(items, output: Path) -> PackSummary:
    size = sum((len(item.data) + 4095) // 4096 for item in items)
    blocks = max(8192, 2 * size + 4096)
    with tempfile.TemporaryDirectory(dir=output.parent) as name:
        stage = Path(name) / "stage"
        stage.mkdir()
        for item in items:
            dest = stage / normalize_rel_path(item.rel_path)
            if item.kind == KIND_DIR:
                dest.mkdir(exist_ok=True, parents=True)
            else:
                dest.parent.mkdir(exist_ok=True, parents=True)
                with dest.open("xb") as f:
                    f.write(item.data)
            dest.chmod(item.mode & 0o777)
        tmp = Path(name) / "root.ext2"
        subprocess.run(
            [
                "mke2fs",
                "-q",
                "-t",
                "ext2",
                "-r",
                "1",
                "-m",
                "0",
                "-O",
                "none,filetype,sparse_super,large_file",
                "-b",
                "4096",
                "-I",
                "256",
                "-d",
                stage,
                tmp,
                str(blocks),
            ],
            check=True,
        )
        tmp.replace(output)
    return PackSummary(output, image_id(output), len(items), output.stat().st_size)
