"""The copyright notices in the sources of the crates TTAM is built from.

    python3 scripts/release/source_notices.py write
    python3 scripts/release/source_notices.py check DIST

A crate's source files can name more holders than its licence file does, and so can the licence
file of code it vendors; each such notice must go with every copy. The crates are the ones
cargo-about lists for the notices (cargo-about on PATH, run from the repository root). A notice is
a line with `Copyright` followed by `(c)`, `©` or a year, in a source file's header (its leading
run of blank and comment lines) or anywhere in a licence file (LICENSE*, COPYING*, NOTICE*); it
goes on over the next lines while it ends with a comma or "and", a list of holders. A notice needs
no copy of its own when one of the crate's licence texts in the notices holds it word for word,
with runs of white space taken as one space.

`write` keeps the rest in source-notices.txt, which the release appends to the notices: review the
new notices and their files' licences before committing it. `check` fails, naming the crate, the
file and the notice, when one of them is missing from that crate's section of
THIRD-PARTY-LICENSES.txt in an archive in DIST, so a dependency update that brings a new notice
stops the release until the list is written again. Standard library only.
"""

import json
import re
import subprocess
import sys
import tarfile
import tempfile
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
LIST = HERE / "source-notices.txt"
LICENCE = ("LICENSE", "LICENCE", "COPYING", "NOTICE")
SOURCE = {".rs", ".c", ".h", ".cc", ".cpp", ".hpp", ".inl", ".inc", ".S", ".s", ".asm", ".pl"}
COMMENT = re.compile(r"\s*(?:$|//|/\*|\*|#|;)")
MARKER = re.compile(r"^\s*(?://[/!]?|/\*+|\*|#|;)")
NOTICE = re.compile(r"Copyright\s*(?:\(c\)|\(C\)|©|\d).*")
HEAD = "Copyright notices in the sources of {}\n"
RULE = "=" * 80


def words(text: str) -> str:
    return " ".join(text.split())


def about() -> dict:
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp) / "about.json"
        subprocess.run(
            ["cargo", "about", "generate", "--locked", "--format", "json",
             "--manifest-path", str(HERE.parent.parent / "crates" / "ttam" / "Cargo.toml"),
             "-c", str(HERE / "about.toml"), "-o", str(out)],
            check=True,
        )
        return json.loads(out.read_text(encoding="utf-8"))


def header(path: Path) -> list[str]:
    """A licence file whole, a source file's header, nothing of any other file."""
    if not path.is_file():
        return []
    text = path.read_text(encoding="utf-8", errors="replace").splitlines()
    if path.name.upper().startswith(LICENCE):
        return text
    if path.suffix not in SOURCE:
        return []
    lines = []
    for line in text:
        if not COMMENT.match(line):
            break
        lines.append(line)
    return lines


def notices() -> dict[str, dict[str, str]]:
    """Each crate's notices that its licence texts do not hold, with a file that carries each."""
    data = about()
    licences: dict[str, str] = {}
    for licence in data["licenses"]:
        for used in licence["used_by"]:
            key = f"{used['crate']['name']} {used['crate']['version']}"
            licences[key] = licences.get(key, "") + " " + words(licence["text"])
    found: dict[str, dict[str, str]] = {}
    for entry in data["crates"]:
        package = entry["package"]
        key = f"{package['name']} {package['version']}"
        root = Path(package["manifest_path"]).parent
        own: dict[str, str] = {}
        for path in sorted(root.rglob("*")):
            lines = header(path)
            for i, line in enumerate(lines):
                if not (match := NOTICE.search(line)):
                    continue
                notice = words(match.group(0).removesuffix("*/"))
                # A list of holders goes on while a line ends with a comma or "and".
                for more in lines[i + 1 :]:
                    if not (notice.endswith(",") or notice.endswith(" and")):
                        break
                    notice = words(notice + " " + MARKER.sub("", more).removesuffix("*/"))
                if notice not in licences.get(key, ""):
                    own.setdefault(notice, path.relative_to(root).as_posix())
        if own:
            found[key] = dict(sorted(own.items()))
    return dict(sorted(found.items()))


def write() -> None:
    parts = [
        f"\n{RULE}\n{HEAD.format(key)}\nEach source file of {key.split()[0]} is under one of its "
        "licences above. These copyright notices are in its files and not in those texts.\n\n"
        + "".join(f"{notice}\n" for notice in found)
        for key, found in notices().items()
    ]
    LIST.write_text("".join(parts), encoding="utf-8", newline="\n")


def packaged(archive: Path) -> str:
    root = archive.name.removesuffix(".tar.gz").removesuffix(".zip")
    member = f"{root}/THIRD-PARTY-LICENSES.txt"
    if archive.suffix == ".zip":
        with zipfile.ZipFile(archive) as z:
            return z.read(member).decode("utf-8")
    with tarfile.open(archive) as t:
        return t.extractfile(member).read().decode("utf-8")


def section(text: str, key: str) -> str:
    start = text.find(HEAD.format(key))
    if start < 0:
        return ""
    end = text.find(RULE, start)
    return text[start : end if end >= 0 else len(text)]


def check(dist: Path) -> None:
    archives = sorted(p for p in dist.iterdir() if p.name.startswith("ttam-"))
    if not archives:
        sys.exit(f"no archive in {dist}")
    texts = {a.name: packaged(a) for a in archives}
    missing = 0
    for key, found in notices().items():
        print(f"{key}: {len(found)} notices beyond its licence texts")
        for notice, file in found.items():
            absent = [a for a, text in texts.items() if notice not in section(text, key)]
            print(f"  {'MISSING' if absent else 'ok'}: {file}: {notice}")
            missing += bool(absent)
    if missing:
        sys.exit(
            f"{missing} notices are not under their crate in the packaged notices. Run "
            "`python3 scripts/release/source_notices.py write`, review the new notices and the "
            "licences of their files, and commit source-notices.txt."
        )
    print(f"Every notice is under its crate in {len(texts)} archives.")


if __name__ == "__main__":
    if sys.argv[1:] == ["write"]:
        write()
    elif len(sys.argv) == 3 and sys.argv[1] == "check":
        check(Path(sys.argv[2]))
    else:
        sys.exit(__doc__)
