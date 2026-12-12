#!/bin/sh
# Fill the Homebrew formula's version and four checksums from the tarballs' .sha256 files.
#   scripts/update-formula.sh DIST OUT
# STATUS_BASE_URL=file:///dir points the URLs elsewhere, to test before anything is released.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
dist=${1:?usage: scripts/update-formula.sh DIST OUT}
formula=$root/packaging/homebrew/status-cli.rb
out=${2:?usage: scripts/update-formula.sh DIST OUT}
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -n 1)
base=${STATUS_BASE_URL:-"https://github.com/nikhi1g/status-cli/releases/download/v$version"}

filled=$(mktemp)
trap 'rm -f "$filled"' EXIT
# Without the template's own header comment.
sed '/^# Template:/d; /^# The usable formula/d' "$formula" >"$filled"
for target in aarch64-apple-darwin x86_64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl; do
    archive=status-$version-$target.tar.gz
    [ -f "$dist/$archive.sha256" ] || { echo "update-formula: missing $dist/$archive.sha256" >&2; exit 1; }
    sum=$(cut -d ' ' -f 1 "$dist/$archive.sha256")
    # The sha256 line belongs to the URL above it.
    awk -v target="$target" -v url="$base/$archive" -v sum="$sum" '
        $1 == "url" && index($2, target) { sub(/"[^"]*"/, "\"" url "\""); ours = 1; count++ }
        ours && $1 == "sha256" { sub(/"[^"]*"/, "\"" sum "\""); ours = 0; count++ }
        { print }
        END { exit count != 2 }' "$filled" >"$filled.next" || { echo "update-formula: no $target entry" >&2; exit 1; }
    mv "$filled.next" "$filled"
done
cat "$filled" >"$out"
echo "wrote $out for $version"
