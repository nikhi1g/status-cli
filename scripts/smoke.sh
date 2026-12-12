#!/bin/sh
# Run a built `status` the way users will, in throwaway directories.
#   scripts/smoke.sh BINARY [VERSION]
# Works in containers that have neither Git nor `ps`; what is skipped there is printed.
set -eu

binary=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
version=${2-}
work=$(mktemp -d)
sleeper=
cleanup() {
    [ -z "$sleeper" ] || kill "$sleeper" 2>/dev/null || :
    rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
export GIT_CONFIG_GLOBAL=/dev/null XDG_CONFIG_HOME="$work/config"

# check NAME EXPECTED-EXIT COMMAND...: prints the output and leaves it in $work/out
check() {
    name=$1 expected=$2
    shift 2
    echo "--- $name"
    code=0
    "$@" >"$work/out" 2>&1 </dev/null || code=$?
    cat "$work/out"
    [ "$code" = "$expected" ] || { echo "FAIL $name: exit $code, expected $expected" >&2; exit 1; }
}
has() {
    grep -qE -- "$1" "$work/out" || { echo "FAIL $name: no match for: $1" >&2; exit 1; }
}

check version 0 "$binary" --version
has "^status ${version:-[0-9]+[.][0-9]+[.][0-9]+}\$"
check help 0 "$binary" --help >"$work/help"
has '^SYNOPSIS'
check 'unknown option' 2 "$binary" --bogus

mkdir "$work/plain"
printf 'one\ntwo\n' >"$work/plain/marker.txt"
cd "$work/plain"
check 'plain directory' 0 "$binary"
has 'marker\.txt.* 2 lines'
check 'missing path' 1 "$binary" "$work/nowhere"

if command -v git >/dev/null 2>&1; then
    mkdir "$work/repo"
    cd "$work/repo"
    git -c init.defaultBranch=main init -q
    printf 'one\ntwo\n' >marker.txt
    git add marker.txt
    git -c user.name=smoke -c user.email=smoke@example.invalid commit -qm smoke
    git worktree add -q -b side "$work/side-tree"
    echo three >>marker.txt
    : >fresh.txt

    check 'repository with a worktree' 0 "$binary"
    has 'repo .*main'
    has 'side-tree'
    has '^modified .*\+1 .*marker\.txt'
    has '^untracked .*fresh\.txt'
    cp "$work/out" "$work/default"
    check 'LC_ALL=C' 0 env LC_ALL=C "$binary"
    cmp "$work/default" "$work/out" || { echo 'FAIL: the locale changed the output' >&2; exit 1; }
    check 'NO_COLOR' 0 env NO_COLOR=1 "$binary"
    if grep -q "$(printf '\033')\\[" "$work/out"; then echo 'FAIL: styled despite NO_COLOR' >&2; exit 1; fi
    check history 0 "$binary" --history
    has 'smoke'
else
    echo '--- no git here: repository checks skipped'
fi

check 'no git, ps or stty on PATH' 0 env PATH="$work/nothing" "$binary"
has 'marker\.txt'
check 'processes without ps' 0 env PATH="$work/nothing" "$binary" --processes
has '^PROCESSES'

sleep 300 &
sleeper=$!
check processes 0 "$binary" --processes
has '^PROCESSES'
# Linux reads /proc; macOS needs ps.
if [ "$(uname -s)" = Linux ] || ps -axo pid= >/dev/null 2>&1; then
    has "^ *$sleeper .*(sleep|busybox|coreutils)"
else
    echo '--- no usable ps here: process attribution skipped'
fi
echo "smoke: ok ($binary)"
