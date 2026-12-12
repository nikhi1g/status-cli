#!/bin/sh
# Install the released `status` binary for this machine, without sudo:
#   curl -fsSL https://raw.githubusercontent.com/nikhi1g/status-cli/main/scripts/get.sh | sh
# Environment:
#   STATUS_INSTALL_DIR  where to install (default: ~/.local/bin)
#   STATUS_VERSION      a release such as 0.1.0 (default: the latest)
#   STATUS_BASE_URL     a directory holding the tarballs and SHA256SUMS, instead of GitHub
set -eu

fail() {
    echo "status: $*" >&2
    exit 1
}

# Only an earlier version of this program may be replaced.
check_destination() { # FILE
    { [ -e "$1" ] || [ -L "$1" ]; } || return 0
    [ ! -d "$1" ] || fail "$1 is a directory; remove it or set STATUS_INSTALL_DIR"
    "$1" --version </dev/null 2>/dev/null | grep -qE '^status [0-9]+[.][0-9]+[.][0-9]+' ||
        fail "$1 is another program; remove it or set STATUS_INSTALL_DIR"
}

fetch() { # URL FILE
    if command -v curl >/dev/null 2>&1; then
        case $1 in
            # GitHub redirects its downloads; never to anything but https.
            https:*) curl -fsSL --proto '=https' --proto-redir '=https' -o "$2" "$1" ;;
            *) curl -fsSL -o "$2" "$1" ;;
        esac || fail "cannot download $1"
    elif command -v wget >/dev/null 2>&1; then
        wget -q -O "$2" "$1" || fail "cannot download $1"
    else
        fail 'curl or wget is required'
    fi
}

detect_target() {
    machine=$(uname -m)
    case $(uname -s) in
        Darwin)
            # A shell under Rosetta reports x86_64 on Apple silicon.
            [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || :)" != 1 ] || machine=arm64
            system=apple-darwin ;;
        Linux) system=unknown-linux-musl ;;
        *) fail "no prebuilt binary for $(uname -s); build from source instead" ;;
    esac
    case $machine in
        arm64 | aarch64) echo "aarch64-$system" ;;
        x86_64 | amd64) echo "x86_64-$system" ;;
        *) fail "no prebuilt binary for $machine; build from source instead" ;;
    esac
}

# Everything runs from main, so a download cut short does nothing.
main() {
    releases=https://github.com/nikhi1g/status-cli/releases
    target=$(detect_target)
    version=${STATUS_VERSION-}
    version=${version#v}
    directory=${STATUS_INSTALL_DIR:-"${HOME:?}/.local/bin"}

    case $directory in
        /*) ;;
        *) directory=$PWD/$directory ;;
    esac
    check_destination "$directory/status"

    work=$(mktemp -d)
    staged=
    trap 'rm -rf "$work"; [ -z "$staged" ] || rm -f "$staged"' EXIT
    trap 'exit 1' HUP INT TERM

    if [ -n "${STATUS_BASE_URL-}" ]; then
        base=${STATUS_BASE_URL%/}
    elif [ -n "$version" ]; then
        base=$releases/download/v$version
    else
        base=$releases/latest/download
    fi
    fetch "$base/SHA256SUMS" "$work/SHA256SUMS"
    # Lines are "<sha256>  status-<version>-<target>.tar.gz"; the list also tells the version.
    line=$(awk -v start="status-$version" -v end="-$target.tar.gz" '
        index($2, start) == 1 && substr($2, length($2) - length(end) + 1) == end { print; exit }' "$work/SHA256SUMS")
    [ -n "$line" ] || fail "this release has no binary for $target"
    archive=${line##* }
    version=${archive#status-}
    version=${version%"-$target.tar.gz"}
    # Pin the version just read, in case a newer release appears between the two downloads.
    [ -n "${STATUS_BASE_URL-}" ] || base=$releases/download/v$version
    fetch "$base/$archive" "$work/$archive"
    printf '%s\n' "$line" >"$work/expected"
    if command -v sha256sum >/dev/null 2>&1; then
        (cd "$work" && sha256sum -c expected >/dev/null 2>&1) || fail "checksum mismatch for $archive"
    elif command -v shasum >/dev/null 2>&1; then
        (cd "$work" && shasum -a 256 -c expected >/dev/null 2>&1) || fail "checksum mismatch for $archive"
    else
        fail 'sha256sum or shasum is required to verify the download'
    fi
    tar -xzf "$work/$archive" -C "$work" status

    mkdir -p "$directory"
    staged=$directory/.status.$$
    cp "$work/status" "$staged"
    chmod 755 "$staged"
    "$staged" --version >/dev/null || fail "the $target binary does not run here"
    mv -f "$staged" "$directory/status"
    staged=
    echo "installed status $version ($target) as $directory/status"

    other=$(command -v st || :)
    link=$(readlink "$directory/st" 2>/dev/null || :)
    if [ "$link" = status ] || [ "$link" = "$directory/status" ]; then
        echo "kept $directory/st -> status"
    elif [ -e "$directory/st" ] || [ -L "$directory/st" ]; then
        echo "left $directory/st alone: it is another program. For the short name: alias st=status"
    elif [ -n "$other" ]; then
        echo "did not create st: $other already exists. For the short name: alias st=status"
    else
        ln -s status "$directory/st"
        echo "created $directory/st -> status"
    fi
    case :$PATH: in
        *:"$directory":*) ;;
        *) echo "add it to your PATH: export PATH=\"$directory:\$PATH\"" ;;
    esac
}

main
