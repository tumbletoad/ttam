"""The third-party licence notices of each program a release ships.

    python3 scripts/release/notices.py PROGRAM OUT
    python3 scripts/release/notices.py write
    python3 scripts/release/notices.py check VERSION DIST

PROGRAM is `ttam` or `ttam-core`, each the program of the package of that name. Its notices name
exactly the crates Cargo builds it from for the release's platforms: cargo-about (on PATH, run
from the repository root) gives each crate's licence, and `cargo tree` without dev-dependencies
decides which crates are in the program. cargo-about alone counts the optional dependencies that
only the core's own tests turn on. A licence `about.toml` does not accept, or one it cannot
determine, stops here.

A crate's source files can name more holders than its licence file does, and so can the licence
file of code it vendors; each such notice must go with every copy. A notice is a line with
`Copyright` followed by `(c)`, `©` or a year, in a source file's header (its leading run of blank
and comment lines) or anywhere in a licence file (LICENSE*, COPYING*, NOTICE*); it goes on over the
next lines while it ends with a comma or "and", a list of holders. A notice needs no copy of its
own when one of the crate's licence texts in the notices holds it word for word, with runs of
white space taken as one space. The rest are kept in source-notices.txt, a section per crate, and
each program's notices end with the sections of its crates.

`write` writes source-notices.txt for both programs: review the new notices and their files'
licences before committing it. `check` fails when the notices in an archive of VERSION in DIST
name a crate the program is not built from or lack one it is, or lack one of its crates' source
notices, so a dependency update that brings a new notice stops the release until the list is
written again. Standard library only.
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
ROOT = HERE.parent.parent
LIST = HERE / "source-notices.txt"
# Each program, by its package, with the name its notices give it.
PROGRAMS = {"ttam": "TTAM", "ttam-core": "ttam-core, the core of TTAM,"}
LICENCE = ("LICENSE", "LICENCE", "COPYING", "NOTICE")
SOURCE = {".rs", ".c", ".h", ".cc", ".cpp", ".hpp", ".inl", ".inc", ".S", ".s", ".asm", ".pl"}
COMMENT = re.compile(r"\s*(?:$|//|/\*|\*|#|;)")
MARKER = re.compile(r"^\s*(?://[/!]?|/\*+|\*|#|;)")
NOTICE = re.compile(r"Copyright\s*(?:\(c\)|\(C\)|©|\d).*")
SOURCES = "Copyright notices in the sources of "
HEAD = SOURCES + "{}\n"
RULE = "=" * 80


def words(text: str) -> str:
    return " ".join(text.split())


def key(package: dict) -> str:
    return f"{package['name']} {package['version']}"


def built_from(program: str) -> set[str]:
    """The crates Cargo builds `program` from for some platform, the workspace's own left out."""
    tree = subprocess.run(
        ["cargo", "tree", "--locked", "-p", program, "-e", "normal", "--target", "all",
         "--prefix", "none", "-f", "{p}"],
        check=True, capture_output=True, text=True, cwd=ROOT,
    ).stdout
    crates = set()
    for line in tree.splitlines():
        name, version = line.split()[:2]
        if name not in PROGRAMS:
            crates.add(f"{name} {version.removeprefix('v')}")
    return crates


def inventory(program: str) -> dict:
    """cargo-about's licences of the crates `program` is built from.

    cargo-about leaves out the crates of other platforms, `cargo tree` the ones only tests build.
    """
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp) / "about.json"
        subprocess.run(
            ["cargo", "about", "generate", "--locked", "--fail", "--format", "json",
             "--manifest-path", str(ROOT / "crates" / program / "Cargo.toml"),
             "-c", str(HERE / "about.toml"), "-o", str(out)],
            check=True, cwd=ROOT,
        )
        data = json.loads(out.read_text(encoding="utf-8"))
    built = built_from(program)
    data["crates"] = [c for c in data["crates"] if key(c["package"]) in built]
    for licence in data["licenses"]:
        licence["used_by"] = [u for u in licence["used_by"] if key(u["crate"]) in built]
    data["licenses"] = [licence for licence in data["licenses"] if licence["used_by"]]
    return data


def source_notices(data: dict) -> dict[str, dict[str, str]]:
    """Each crate's notices that its licence texts do not hold, with a file that carries each."""
    licences: dict[str, str] = {}
    for licence in data["licenses"]:
        for used in licence["used_by"]:
            crate = key(used["crate"])
            licences[crate] = licences.get(crate, "") + " " + words(licence["text"])
    found: dict[str, dict[str, str]] = {}
    for entry in data["crates"]:
        crate = key(entry["package"])
        root = Path(entry["package"]["manifest_path"]).parent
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
                if notice not in licences.get(crate, ""):
                    own.setdefault(notice, path.relative_to(root).as_posix())
        if own:
            found[crate] = dict(sorted(own.items()))
    return found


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


def sections() -> dict[str, str]:
    """source-notices.txt's section of each crate, by the crate."""
    parts = LIST.read_text(encoding="utf-8").split(f"\n{RULE}\n")[1:]
    return {part.splitlines()[0].removeprefix(SOURCES): f"\n{RULE}\n{part}" for part in parts}


def render(program: str, data: dict) -> str:
    counts: dict[tuple[str, str], int] = {}
    for licence in data["licenses"]:
        name = (licence["name"], licence["id"])
        counts[name] = counts.get(name, 0) + len(licence["used_by"])
    text = (
        "Third-party licences\n\n"
        f"{PROGRAMS[program]} is built from the Rust crates below.\nTheir licences ask that their "
        "notices go with the program, so each licence's text follows with\nthe crates it covers. "
        "TTAM's own licence is in LICENSE.\n\n"
    )
    for (name, _), count in sorted(counts.items(), key=lambda item: (-item[1], item[0][1])):
        text += f"{name}: {count}\n"
    for licence in data["licenses"]:
        text += f"\n{RULE}\n{licence['name']} ({licence['id']})\n\nUsed by:\n"
        text += "".join(f"  {key(used['crate'])}\n" for used in licence["used_by"])
        text += f"\n{licence['text']}\n"
    built = {key(c["package"]) for c in data["crates"]}
    own = sections()
    return text + "".join(own[crate] for crate in sorted(own) if crate in built)


def generate(program: str, out: Path) -> None:
    out.write_bytes(render(program, inventory(program)).encode("utf-8"))


def write() -> None:
    found: dict[str, dict[str, str]] = {}
    for program in PROGRAMS:
        found.update(source_notices(inventory(program)))
    LIST.write_bytes(
        "".join(
            f"\n{RULE}\n{HEAD.format(crate)}\nEach source file of {crate.split()[0]} is under one "
            "of its licences above. These copyright notices are in its files and not in those "
            "texts.\n\n" + "".join(f"{notice}\n" for notice in found[crate])
            for crate in sorted(found)
        ).encode("utf-8")
    )


def packaged(archive: Path) -> str:
    root = archive.name.removesuffix(".tar.gz").removesuffix(".zip")
    member = f"{root}/THIRD-PARTY-LICENSES.txt"
    if archive.suffix == ".zip":
        with zipfile.ZipFile(archive) as z:
            return z.read(member).decode("utf-8")
    with tarfile.open(archive) as t:
        return t.extractfile(member).read().decode("utf-8")


def named(text: str) -> set[str]:
    """The crates the notices name: under each licence's "Used by:" and each source section."""
    crates = set(re.findall(rf"^{SOURCES}(.+)$", text, re.M))
    for used in re.findall(r"^Used by:\n((?:  .+\n)+)", text, re.M):
        crates.update(line.strip() for line in used.splitlines())
    return crates


def section(text: str, crate: str) -> str:
    start = text.find(HEAD.format(crate))
    if start < 0:
        return ""
    end = text.find(RULE, start)
    return text[start : end if end >= 0 else len(text)]


def check(version: str, dist: Path) -> None:
    failed = 0
    for program in PROGRAMS:
        archives = sorted(
            p for p in dist.iterdir()
            if p.name.startswith(f"{program}-{version}-") and p.name.endswith((".tar.gz", ".zip"))
        )
        if not archives:
            sys.exit(f"no archive of {program} {version} in {dist}")
        data = inventory(program)
        built = {key(c["package"]) for c in data["crates"]}
        texts = {a.name: packaged(a) for a in archives}
        for archive, text in texts.items():
            missing, extra = sorted(built - named(text)), sorted(named(text) - built)
            if missing or extra:
                failed += 1
                print(f"{archive} lacks {missing} and names {extra}, which it is not built from")
        print(f"{program}: {len(built)} crates, named in {len(texts)} archives' notices")
        for crate, found in source_notices(data).items():
            print(f"{crate}: {len(found)} notices beyond its licence texts")
            for notice, file in found.items():
                absent = [a for a, text in texts.items() if notice not in section(text, crate)]
                print(f"  {'MISSING' if absent else 'ok'}: {file}: {notice}")
                failed += bool(absent)
    if failed:
        sys.exit(
            f"{failed} failures. A crate missing from the notices or one too many: pack them again "
            "with `notices.py PROGRAM OUT`. A source notice missing: run "
            "`python3 scripts/release/notices.py write`, review the new notices and the licences "
            "of their files, and commit source-notices.txt."
        )
    print("Every archive's notices name exactly its program's crates, with their source notices.")


if __name__ == "__main__":
    args = sys.argv[1:]
    if args == ["write"]:
        write()
    elif len(args) == 3 and args[0] == "check":
        check(args[1], Path(args[2]))
    elif len(args) == 2 and args[0] in PROGRAMS:
        generate(args[0], Path(args[1]))
    else:
        sys.exit(__doc__)
