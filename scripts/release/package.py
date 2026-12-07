"""Packs the release archives and their SHA256SUMS.

    python3 scripts/release/package.py VERSION BINARIES NOTICES OUT

BINARIES holds one folder per platform, `bin-<platform>`, with that platform's binary. Each
platform becomes `ttam-<VERSION>-<platform>.tar.gz`, or `.zip` for Windows, holding one folder of
the same name with the binary, LICENSE and the third-party licence notices. Every entry gets the
time SOURCE_DATE_EPOCH (the commit's time), fixed permissions and no owner, in a fixed order, so
the same inputs give the same bytes. Standard library only.
"""

import gzip
import hashlib
import io
import os
import sys
import tarfile
import time
import zipfile
from pathlib import Path

LICENSE = Path(__file__).resolve().parents[2] / "LICENSE"


def entries(platform: str, binaries: Path, notices: Path) -> list[tuple[str, bytes, int]]:
    name = "ttam.exe" if platform.startswith("win-") else "ttam"
    binary = binaries / f"bin-{platform}" / name
    return [
        (name, binary.read_bytes(), 0o755),
        ("LICENSE", LICENSE.read_bytes(), 0o644),
        ("THIRD-PARTY-LICENSES.txt", notices.read_bytes(), 0o644),
    ]


def tar_gz(path: Path, root: str, files: list[tuple[str, bytes, int]], mtime: int) -> None:
    def info(name: str, mode: int, kind: bytes, size: int = 0) -> tarfile.TarInfo:
        entry = tarfile.TarInfo(name)
        entry.type, entry.mode, entry.size, entry.mtime = kind, mode, size, mtime
        return entry

    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode="w", format=tarfile.USTAR_FORMAT) as tar:
        tar.addfile(info(f"{root}/", 0o755, tarfile.DIRTYPE))
        for name, content, mode in files:
            tar.addfile(info(f"{root}/{name}", mode, tarfile.REGTYPE, len(content)), io.BytesIO(content))
    with path.open("wb") as out, gzip.GzipFile(filename="", mode="wb", fileobj=out, mtime=mtime) as gz:
        gz.write(data.getvalue())


def zip_(path: Path, root: str, files: list[tuple[str, bytes, int]], mtime: int) -> None:
    stamp = time.gmtime(max(mtime, 315532800))[:6]  # A zip cannot date a file before 1980.
    with zipfile.ZipFile(path, "w") as archive:
        for name, content, mode in files:
            entry = zipfile.ZipInfo(f"{root}/{name}", stamp)
            entry.create_system = 3  # Unix, so that the mode below is read and the host does not show.
            entry.external_attr = (0o100000 | mode) << 16
            entry.compress_type = zipfile.ZIP_DEFLATED
            archive.writestr(entry, content, compresslevel=9)


def main() -> None:
    version, binaries, notices, out = sys.argv[1], Path(sys.argv[2]), Path(sys.argv[3]), Path(sys.argv[4])
    mtime = int(os.environ["SOURCE_DATE_EPOCH"])
    platforms = sorted(d.name.removeprefix("bin-") for d in binaries.iterdir() if d.name.startswith("bin-"))
    if not platforms:
        sys.exit(f"no bin-<platform> folder in {binaries}")
    out.mkdir(parents=True, exist_ok=True)
    sums = []
    for platform in platforms:
        root = f"ttam-{version}-{platform}"
        files = entries(platform, binaries, notices)
        if platform.startswith("win-"):
            archive = out / f"{root}.zip"
            zip_(archive, root, files, mtime)
        else:
            archive = out / f"{root}.tar.gz"
            tar_gz(archive, root, files, mtime)
        sums.append(f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {archive.name}\n")
    (out / "SHA256SUMS").write_text("".join(sums), encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
