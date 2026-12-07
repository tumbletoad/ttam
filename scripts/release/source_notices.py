"""The copyright notices in the sources of the crates whose licence about.toml clarifies.

    python3 scripts/release/source_notices.py write
    python3 scripts/release/source_notices.py check DIST

A clarified crate's notices come from the licence files about.toml names, but its source files
carry copyright notices of their own, which must go with every copy. `write` lists them in
source-notices.txt, which the release appends to the notices; review the list and the licences
of any new holder before committing it. `check` fails when a notice in the sources is missing from
THIRD-PARTY-LICENSES.txt in any archive in DIST, so a crate update that adds one stops the release.
Run from the repository root, with the crates fetched. Standard library only.
"""

import json
import re
import subprocess
import sys
import tarfile
import zipfile
from pathlib import Path

CRATES = ("ring",)
LIST = Path(__file__).resolve().parent / "source-notices.txt"
NOTICE = re.compile(r"Copyright\s+(?:\(c\)\s*)?\d{4}.*")


def crates() -> list[tuple[str, str, Path]]:
    metadata = json.loads(
        subprocess.run(
            ["cargo", "metadata", "--format-version", "1", "--locked"],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
    )
    found = [
        (p["name"], p["version"], Path(p["manifest_path"]).parent)
        for p in metadata["packages"]
        if p["name"] in CRATES
    ]
    if sorted(name for name, _, _ in found) != sorted(CRATES):
        sys.exit(f"expected one of each of {CRATES} in the dependency graph, found {found}")
    return found


def notices(root: Path) -> list[str]:
    lines = set()
    for path in root.rglob("*"):
        if not path.is_file():
            continue
        for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
            if match := NOTICE.search(line):
                lines.add(match.group(0).removesuffix("*/").strip())
    return sorted(lines)


def write() -> None:
    parts = []
    for name, version, root in crates():
        parts.append(
            "\n================================================================================\n"
            f"Copyright notices in the sources of {name} {version}\n\n"
            f"Each source file of {name} is under one of its licences above. These are the copyright\n"
            "notices its files carry.\n\n" + "".join(f"{line}\n" for line in notices(root))
        )
    LIST.write_text("".join(parts), encoding="utf-8", newline="\n")


def packaged(archive: Path) -> str:
    root = archive.name.removesuffix(".tar.gz").removesuffix(".zip")
    member = f"{root}/THIRD-PARTY-LICENSES.txt"
    if archive.suffix == ".zip":
        with zipfile.ZipFile(archive) as z:
            return z.read(member).decode("utf-8")
    with tarfile.open(archive) as t:
        return t.extractfile(member).read().decode("utf-8")


def check(dist: Path) -> None:
    archives = sorted(p for p in dist.iterdir() if p.name.startswith("ttam-"))
    if not archives:
        sys.exit(f"no archive in {dist}")
    texts = {a.name: packaged(a) for a in archives}
    missing = []
    for name, version, root in crates():
        lines = notices(root)
        print(f"{name} {version}: {len(lines)} notices")
        for line in lines:
            absent = [a for a, text in texts.items() if line not in text]
            print(f"  {'MISSING' if absent else 'ok'}: {line}")
            missing += absent
    if missing:
        sys.exit(
            "A notice in the sources is not in the packaged notices. Run "
            "`python3 scripts/release/source_notices.py write`, review the new notices and the "
            "licences of their files, and commit source-notices.txt."
        )
    print(f"Every notice is in {len(texts)} archives.")


if __name__ == "__main__":
    if sys.argv[1:] == ["write"]:
        write()
    elif len(sys.argv) == 3 and sys.argv[1] == "check":
        check(Path(sys.argv[2]))
    else:
        sys.exit(__doc__)
