"""Writes what the release's programs must print, from the tree they were built from.

    python3 scripts/release/expected.py VERSION OUT

OUT gets one file per command that scripts/release/run.sh compares byte for byte: `ttam --version`,
`ttam-core --version` and `ttam-core query` with its input closed, whose one line is the hello.
The build is what the core's build script asks git for, and the hello's two numbers are the
constants of the lines schema in the tree. Standard library only.
"""

import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def main() -> None:
    version, out = sys.argv[1], Path(sys.argv[2])
    # As crates/ttam-core/build.rs asks: git lengthens the abbreviation when 12 are ambiguous.
    build = subprocess.run(
        ["git", "rev-parse", "--short=12", "HEAD"], check=True, capture_output=True, text=True, cwd=ROOT
    ).stdout.strip()
    (schema,) = (ROOT / "schemas").glob("lines-v*.schema.json")
    hello = json.loads(schema.read_text(encoding="utf-8"))["$defs"]["Hello"]["properties"]
    line = {
        "type": hello["type"]["const"],
        "version": version,
        "build": build,
        "schema_version": hello["schema_version"]["const"],
        "query_version": hello["query_version"]["const"],
    }
    out.mkdir(parents=True, exist_ok=True)
    for name, text in {
        "ttam--version": f"ttam {version}\n",
        "ttam-core--version": f"ttam-core {version}\n",
        "ttam-core-query": json.dumps(line, separators=(",", ":")) + "\n",
    }.items():
        (out / name).write_bytes(text.encode("utf-8"))


if __name__ == "__main__":
    main()
