#!/bin/sh
# Runs the two programs of a release as their users first run them, from the folders their archives
# unpacked into the current folder, and writes nothing there.
#
#     sh scripts/release/run.sh VERSION PLATFORM EXPECTED
#
# EXPECTED holds what each command must print, written by expected.py from the tagged tree. Each
# command must exit 0, and the output of each but `ttam --demo --once` must be those bytes.
# `ttam --demo --once` only has to print something: it proves the program starts and exits 0.
# `ttam-core query` runs with its input closed, in a new empty home and with nothing else of the
# environment, so that it reads nothing of the machine. POSIX sh and the tools of Debian 10.
set -eu
version=$1 platform=$2 expected=$3
exe=
case $platform in win-*) exe=.exe ;; esac
app=./ttam-$version-$platform/ttam$exe
core=./ttam-core-$version-$platform/ttam-core$exe
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/home"

"$app" --version > "$work/out"
cmp "$expected/ttam--version" "$work/out"
"$app" --demo --once > "$work/out"
test -s "$work/out"
head -5 "$work/out"

"$core" --version > "$work/out"
cmp "$expected/ttam-core--version" "$work/out"
case $platform in
  # In Git Bash. A Windows program needs SYSTEMROOT, and takes its home as a Windows path.
  win-*) env -i SYSTEMROOT="${SYSTEMROOT:-$SystemRoot}" USERPROFILE="$(cygpath -w "$work/home")" \
    "$core" query < /dev/null > "$work/out" ;;
  *) env -i HOME="$work/home" "$core" query < /dev/null > "$work/out" ;;
esac
cat "$work/out"
cmp "$expected/ttam-core-query" "$work/out"
