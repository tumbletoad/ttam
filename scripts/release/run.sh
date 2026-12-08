#!/bin/sh
# Runs the two programs of a release as their users first run them, from the folders their archives
# unpacked into the current folder, and writes nothing there.
#
#     sh scripts/release/run.sh VERSION PLATFORM
#
# `ttam-core query` runs with its input closed, in a new empty home and with nothing else of the
# environment, so that it reads nothing of the machine: its one line must be the hello of VERSION.
set -eu
version=$1 platform=$2
exe=
case $platform in win-*) exe=.exe ;; esac
app=./ttam-$version-$platform/ttam$exe
core=./ttam-core-$version-$platform/ttam-core$exe
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/home"

test "$("$app" --version)" = "ttam $version"
"$app" --demo --once > "$work/demo.txt"
test -s "$work/demo.txt"
head -5 "$work/demo.txt"

test "$("$core" --version)" = "ttam-core $version"
case $platform in
  # In Git Bash. A Windows program needs SYSTEMROOT, and takes its home as a Windows path.
  win-*) hello=$(env -i SYSTEMROOT="${SYSTEMROOT:-$SystemRoot}" USERPROFILE="$(cygpath -w "$work/home")" \
    "$core" query < /dev/null) ;;
  *) hello=$(env -i HOME="$work/home" "$core" query < /dev/null) ;;
esac
echo "$hello"
case $hello in
  *"
"*) echo "ttam-core query wrote more than one line" >&2; exit 1 ;;
  "{\"type\":\"hello\",\"version\":\"$version\","*) ;;
  *) echo "ttam-core query did not say hello with version $version" >&2; exit 1 ;;
esac
