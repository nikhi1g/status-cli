#!/bin/sh
# Test install.sh, get.sh's refusals and cmux-tab-open against scratch directories and a stand-in for cmux.
#   scripts/test-install.sh
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
trap 'exit 1' HUP INT TERM
fail() {
    echo "FAIL: $*" >&2
    exit 1
}
cd "$work"

echo '--- install.sh, from another directory, with the target directory configured elsewhere'
CARGO_TARGET_DIR="$work/elsewhere" STATUS_INSTALL_DIR="$work/bin" "$root/install.sh" >"$work/log" 2>&1 || { cat "$work/log"; fail install.sh; }
grep 'is not on your PATH' "$work/log"
"$work/bin/st" --version
[ "$(readlink "$work/bin/st")" = status ] || fail 'st is not a link to status'
STATUS_INSTALL_DIR="$work/bin" PATH="$work/bin:$PATH" "$root/install.sh" >"$work/log" 2>&1 || { cat "$work/log"; fail 'second install'; }
! grep -E 'PATH|another program' "$work/log" || fail 'unexpected notice'

echo '--- an st that belongs to something else'
mkdir "$work/taken"
echo mine >"$work/taken/st"
STATUS_INSTALL_DIR="$work/taken" "$root/install.sh" >"$work/log" 2>&1
grep 'left alone' "$work/log"
grep -qx mine "$work/taken/st" || fail 'replaced a foreign st'
"$work/taken/status" --version

echo '--- a relative directory, and an st that links to the absolute path of its status'
mkdir "$work/here"
ln -s "$work/here/rel/status" "$work/here/st-link"
mkdir "$work/here/rel"
mv "$work/here/st-link" "$work/here/rel/st"
(cd "$work/here" && STATUS_INSTALL_DIR=rel "$root/install.sh") >"$work/log" 2>&1 || { cat "$work/log"; fail 'relative directory'; }
[ ! -e "$root/rel" ] || fail 'installed inside the checkout'
! grep 'another program' "$work/log" || fail 'did not recognise its own st'
grep -F "export PATH=\"$work/here/rel:" "$work/log" || fail 'the PATH hint is not absolute'
"$work/here/rel/st" --version

echo '--- a status that belongs to something else, or is a directory'
mkdir -p "$work/foreign" "$work/directory/status"
printf '#!/bin/sh\necho other 1.0.0\n' >"$work/foreign/status"
chmod +x "$work/foreign/status"
cp "$work/foreign/status" "$work/foreign.before"
for installer in install.sh scripts/get.sh; do
    for case in foreign:'is another program' directory:'is a directory'; do
        if STATUS_INSTALL_DIR="$work/${case%%:*}" STATUS_BASE_URL="file://$work/nowhere" sh "$root/$installer" >"$work/log" 2>&1; then
            fail "$installer installed over: ${case%%:*}"
        fi
        grep "${case#*:}" "$work/log" || { cat "$work/log"; fail "$installer gave no reason"; }
    done
done
cmp "$work/foreign.before" "$work/foreign/status" || fail 'changed a foreign status'
[ -z "$(ls -A "$work/directory/status")" ] || fail 'wrote into the status directory'

echo '--- no cargo'
if PATH=/usr/bin:/bin command -v cargo >/dev/null 2>&1; then
    echo 'skipped: cargo is in /usr/bin'
else
    if PATH=/usr/bin:/bin STATUS_INSTALL_DIR="$work/none" "$root/install.sh" 2>"$work/log"; then fail 'installed without cargo'; fi
    grep 'cargo not found' "$work/log"
fi

[ "$(uname -s)" = Darwin ] || { echo 'install: ok (cmux-tab-open is macOS only)'; exit 0; }
echo '--- cmux-tab-open'
# Never the real cmux, even where it is installed.
sed 's|/Applications/cmux.app|/nonexistent|' "$root/cmux-tab-open" >"$work/opener"
mkdir "$work/fake" "$work/home" "$work/it's a dir"
cat >"$work/fake/cmux" <<'FAKE'
#!/bin/sh
[ "$1" != rpc ] || { echo call >>"$CALLS"; printf '%s' "$3" >"$CALLS.json"; }
FAKE
# shellcheck disable=SC2016 # expanded by the script it writes
printf '#!/bin/sh\nprintf "%%s\\n" "$@" >"$CALLS.edited"\n' >"$work/fake/nvim"
cp "$work/fake/nvim" "$work/fake/myedit"
chmod +x "$work/fake"/*
export CALLS="$work/calls" HOME="$work/home" PATH="$work/fake:/usr/bin:/bin"
unset XDG_CONFIG_HOME VISUAL EDITOR
file="$work/it's a dir/a \"b\" \\ \$x é.txt"
: >"$file"
open_file() { # EXPECTED-ARGUMENTS
    : >"$CALLS"
    sh "$work/opener" "$file"
    [ "$(wc -l <"$CALLS")" -eq 1 ] || fail 'not exactly one RPC'
    plutil -convert xml1 -o /dev/null "$CALLS.json" || fail 'invalid JSON'
    [ "$(plutil -extract working_directory raw -o - "$CALLS.json")" = "$work/it's a dir" ] || fail 'working directory'
    # What cmux does with it; -l is dropped because login files may reset PATH.
    sh -c "$(plutil -extract initial_command raw -o - "$CALLS.json" | sed '1s|^/bin/sh -lc |/bin/sh -c |')"
    [ "$(cat "$CALLS.edited")" = "$1" ] || fail "editor got: $(cat "$CALLS.edited")"
}
open_file "-n
$file"
EDITOR='myedit --editor' open_file "--editor
$file"
EDITOR='myedit --editor' VISUAL='myedit --visual' open_file "--visual
$file"
mkdir -p "$HOME/.config/status"
printf 'links = osc8\neditor = other\neditor = myedit --settings\neditor =\n' >"$HOME/.config/status/settings"
VISUAL='myedit --visual' open_file "--settings
$file"
rm "$work/fake/cmux"
if sh "$work/opener" "$file" 2>"$work/log"; then fail 'succeeded without cmux'; fi
grep 'cmux is not installed' "$work/log"
echo 'install: ok'
