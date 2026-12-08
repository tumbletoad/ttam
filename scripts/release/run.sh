#!/bin/sh
# Runs the two programs of a release as their users first run them, from the folders their archives
# unpacked into the current folder, and writes nothing there.
#
#     sh scripts/release/run.sh VERSION BUILD PLATFORM
#
# BUILD is the commit the programs were built from, in the 12 characters `ttam-core` names it by.
# Each command must exit 0 and write exactly the expected bytes. `ttam-core query` runs with its
# input closed, in a new empty home and with nothing else of the environment, so that it reads
# nothing of the machine: it must write one line, the hello of VERSION and BUILD.
#
# POSIX sh and the tools of a minimal Debian 10 (no JSON parser): the hello is matched whole.
set -eu
version=$1 build=$2 platform=$3
exe=
case $platform in win-*) exe=.exe ;; esac
app=./ttam-$version-$platform/ttam$exe
core=./ttam-core-$version-$platform/ttam-core$exe
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/home"

"$app" --version > "$work/out"
printf 'ttam %s\n' "$version" | cmp - "$work/out"
"$app" --demo --once > "$work/out"
test -s "$work/out"
head -5 "$work/out"

"$core" --version > "$work/out"
printf 'ttam-core %s\n' "$version" | cmp - "$work/out"
case $platform in
  # In Git Bash. A Windows program needs SYSTEMROOT, and takes its home as a Windows path.
  win-*) env -i SYSTEMROOT="${SYSTEMROOT:-$SystemRoot}" USERPROFILE="$(cygpath -w "$work/home")" \
    "$core" query < /dev/null > "$work/out" ;;
  *) env -i HOME="$work/home" "$core" query < /dev/null > "$work/out" ;;
esac
cat "$work/out"
fail() { echo "ttam-core query: $1" >&2; exit 1; }
# One line end, and it ends the file.
[ "$(wc -l < "$work/out")" -eq 1 ] && [ "$(grep -c '' "$work/out")" -eq 1 ] || fail "not exactly one line"
# A JSON object of exactly these fields, the two versions integers.
quoted=$(printf '%s' "$version" | sed 's/[.+]/\\&/g')
grep -Exq "\\{\"type\":\"hello\",\"version\":\"$quoted\",\"build\":\"$build\",\"schema_version\":[1-9][0-9]*,\"query_version\":[1-9][0-9]*\\}" "$work/out" ||
  fail "not the hello of $version, build $build"
