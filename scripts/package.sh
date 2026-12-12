#!/bin/sh
# Build dist/status-<version>-<target>.tar.gz (status, LICENSE, README.md) and its .sha256.
#   scripts/package.sh <target-triple>
set -eu

target=${1:?usage: scripts/package.sh <target-triple>}
cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)

# The oldest macOS each artifact runs on: the Rust target's own floor. Every API newer than that
# would have to be looked up at run time.
case $target in
    aarch64-apple-darwin) export MACOSX_DEPLOYMENT_TARGET=11.0 ;;
    x86_64-apple-darwin) export MACOSX_DEPLOYMENT_TARGET=10.12 ;;
    x86_64-unknown-linux-musl | aarch64-unknown-linux-musl) ;;
    *) echo "package: unsupported target $target" >&2; exit 2 ;;
esac

# Panic messages name dependency sources; do not ship the builder's home directory in them.
export RUSTFLAGS="${RUSTFLAGS-} --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"
cargo build --release --locked --target "$target"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
trap 'exit 1' HUP INT TERM
cp "target/$target/release/status" LICENSE README.md "$stage/"
chmod 755 "$stage/status"
chmod 644 "$stage/LICENSE" "$stage/README.md"

case $target in
    *-apple-darwin)
        # Cargo's own strip only warns when the toolchain's rust-objcopy is broken.
        strip "$stage/status"
        if nm "$stage/status" | grep -v ' U ' | grep -qv ' __mh_execute_header$'; then
            echo 'package: the binary is not stripped' >&2
            exit 1
        fi
        codesign --force --sign - "$stage/status"
        codesign --verify --strict "$stage/status"
        # LC_BUILD_VERSION says `minos`, the older LC_VERSION_MIN_MACOSX says `version`.
        minimum=$(otool -l "$stage/status" | awk '
            $1 == "cmd" { command = $2 }
            command == "LC_BUILD_VERSION" && $1 == "minos" { print $2; exit }
            command == "LC_VERSION_MIN_MACOSX" && $1 == "version" { print $2; exit }')
        if [ "$minimum" != "$MACOSX_DEPLOYMENT_TARGET" ]; then
            echo "package: minimum macOS is '$minimum', expected $MACOSX_DEPLOYMENT_TARGET" >&2
            exit 1
        fi
        echo "minimum macOS: $minimum"
        ;;
    *)
        if readelf -S "$stage/status" | grep -q '[.]symtab'; then
            echo 'package: the binary is not stripped' >&2
            exit 1
        fi
        ;;
esac

mkdir -p dist
archive="status-$version-$target.tar.gz"
# No AppleDouble files and no local user name in the archive.
COPYFILE_DISABLE=1 tar --numeric-owner -czf "dist/$archive" -C "$stage" status LICENSE README.md
cd dist
if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$archive" > "$archive.sha256"
else
    shasum -a 256 "$archive" > "$archive.sha256"
fi
cat "$archive.sha256"
