#!/bin/sh
# CI only: install and test the Homebrew formula from a throwaway tap, with its URLs pointing at
# the tarballs in DIST.
#   scripts/test-formula.sh DIST [--with-st]    (--with-st: homebrew-core's st is installed first)
set -eu

[ "${GITHUB_ACTIONS-}" = true ] || { echo 'test-formula: changes the Homebrew installation; CI only' >&2; exit 2; }
root=$(cd "$(dirname "$0")/.." && pwd)
dist=$(cd "$1" && pwd)
mode=${2-}
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -n 1)
export HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_CLEANUP=1 HOMEBREW_NO_ENV_HINTS=1

tap=status-test/local
formula=$tap/status-cli
brew --version
brew tap-new --no-git "$tap"
file=$(brew --repository "$tap")/Formula/status-cli.rb
mkdir -p "$(dirname "$file")"
# The directory is named like the release tag, so Homebrew reads the version as it will there.
mirror=$(mktemp -d)/v$version
mkdir "$mirror"
cp "$dist"/* "$mirror/"
STATUS_BASE_URL="file://$mirror" "$root/scripts/update-formula.sh" "$dist" "$file"

[ "$mode" != --with-st ] || brew install st
brew install "$formula"
bin=$(brew --prefix)/bin
"$bin/status" --version | grep -x "status $version"
ls -l "$bin/status" "$bin/st"
brew caveats "$formula" 2>/dev/null || brew info "$formula"
case $(readlink "$bin/st") in
    */status-cli/*) owner=status-cli ;;
    *) owner=other ;;
esac
if [ "$mode" = --with-st ]; then
    [ "$owner" = other ]
    printf '1\n2\n3\n' | "$bin/st" --sum | grep -x 6
    brew info "$formula" | grep 'alias st=status'
else
    [ "$owner" = status-cli ]
    "$bin/st" --version | grep -x "status $version"
fi
brew test "$formula"

if [ "$mode" = --with-st ]; then
    echo '--- the other order: status-cli first, then st'
    brew uninstall "$formula" st
    brew install "$formula"
    brew install st || echo "brew install st exited $?"
    ls -l "$bin/status" "$bin/st"
    "$bin/status" --version | grep -x "status $version"
else
    # The formula as it will be published, with its GitHub URLs.
    "$root/scripts/update-formula.sh" "$dist" "$file"
    failed=
    brew style "$formula" || failed=style
    brew audit --strict --formula "$formula" || failed="$failed audit"
    [ -z "$failed" ] || { echo "test-formula: failed: $failed" >&2; exit 1; }
fi
brew uninstall "$formula"
echo 'formula: ok'
