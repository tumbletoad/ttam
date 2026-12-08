"""Packs the release archives and their SHA256SUMS.

    python3 scripts/release/package.py VERSION BINARIES NOTICES OUT

BINARIES holds one folder per platform, `bin-<platform>`, with that platform's two programs, and
NOTICES the third-party licence notices of each, `<program>.txt` (notices.py). Each program of each
platform becomes `<program>-<VERSION>-<platform>.tar.gz`, or `.zip` for Windows, holding one folder
of the same name with the program, LICENSE and its notices. `ttam-json-<VERSION>.tar.gz` holds the
JSON contract: the schemas and the recorded conversations of `query`. Every entry gets the time
SOURCE_DATE_EPOCH (the commit's time), fixed permissions and no owner, in a fixed order, so the
same inputs give the same bytes. Standard library only.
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

ROOT = Path(__file__).resolve().parents[2]
LICENSE = ROOT / "LICENSE"
PROGRAMS = ("ttam", "ttam-core")
CONVERSATIONS = ("query-usage-on.jsonl", "query-usage-off.jsonl")

Files = list[tuple[str, bytes, int]]


def program(name: str, platform: str, binaries: Path, notices: Path) -> Files:
    binary = name + (".exe" if platform.startswith("win-") else "")
    return [
        (binary, (binaries / f"bin-{platform}" / binary).read_bytes(), 0o755),
        ("LICENSE", LICENSE.read_bytes(), 0o644),
        ("THIRD-PARTY-LICENSES.txt", (notices / f"{name}.txt").read_bytes(), 0o644),
    ]


def contract() -> Files:
    schemas = sorted((ROOT / "schemas").glob("*.json"))
    return (
        [("LICENSE", LICENSE.read_bytes(), 0o644)]
        + [(f"schemas/{p.name}", p.read_bytes(), 0o644) for p in schemas]
        + [(f"conversations/{name}", (ROOT / "tests/fixtures/json" / name).read_bytes(), 0o644)
           for name in CONVERSATIONS]
    )


def tar_gz(path: Path, root: str, files: Files, mtime: int) -> None:
    def info(name: str, mode: int, kind: bytes, size: int = 0) -> tarfile.TarInfo:
        entry = tarfile.TarInfo(name)
        entry.type, entry.mode, entry.size, entry.mtime = kind, mode, size, mtime
        return entry

    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode="w", format=tarfile.USTAR_FORMAT) as tar:
        made = set()
        for name, content, mode in files:
            # Each folder comes before the first file in it.
            for folder in [root, *(f"{root}/{d}" for d in Path(name).parent.parts)]:
                if folder not in made:
                    made.add(folder)
                    tar.addfile(info(f"{folder}/", 0o755, tarfile.DIRTYPE))
            tar.addfile(info(f"{root}/{name}", mode, tarfile.REGTYPE, len(content)), io.BytesIO(content))
    with path.open("wb") as out, gzip.GzipFile(filename="", mode="wb", fileobj=out, mtime=mtime) as gz:
        gz.write(data.getvalue())


def zip_(path: Path, root: str, files: Files, mtime: int) -> None:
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
    archives = []
    for platform in platforms:
        for name in PROGRAMS:
            root = f"{name}-{version}-{platform}"
            files = program(name, platform, binaries, notices)
            if platform.startswith("win-"):
                archives.append(out / f"{root}.zip")
                zip_(archives[-1], root, files, mtime)
            else:
                archives.append(out / f"{root}.tar.gz")
                tar_gz(archives[-1], root, files, mtime)
    archives.append(out / f"ttam-json-{version}.tar.gz")
    tar_gz(archives[-1], f"ttam-json-{version}", contract(), mtime)
    sums = "".join(f"{hashlib.sha256(a.read_bytes()).hexdigest()}  {a.name}\n" for a in sorted(archives))
    (out / "SHA256SUMS").write_bytes(sums.encode("utf-8"))


if __name__ == "__main__":
    main()
