#!/bin/sh
# Build this checkout and install `status`, `st` and, where cmux exists, `cmux-tab-open`.
# STATUS_INSTALL_DIR changes where (default: ~/.local/bin).
set -eu

install_dir=${STATUS_INSTALL_DIR:-"${HOME}/.local/bin"}
case ${install_dir} in
    /*) ;;
    *) install_dir=${PWD}/${install_dir} ;; # relative to the caller, not to this checkout
esac
cd "$(dirname "$0")"
command -v cargo >/dev/null 2>&1 || {
    echo 'install: cargo not found; install Rust 1.89 or newer (https://rustup.rs), then run this again' >&2
    exit 1
}
destination="${install_dir}/status"
# Only an earlier version of this program may be replaced.
if [ -d "${destination}" ]; then
    echo "install: ${destination} is a directory; remove it or set STATUS_INSTALL_DIR" >&2
    exit 1
elif { [ -e "${destination}" ] || [ -L "${destination}" ]; } &&
    ! "${destination}" --version </dev/null 2>/dev/null | grep -qE '^status [0-9]+[.][0-9]+[.][0-9]+'; then
    echo "install: ${destination} is another program; remove it or set STATUS_INSTALL_DIR" >&2
    exit 1
fi
# An explicit target directory, and no old binary in it: a build that went elsewhere must not install a stale one.
rm -f target/release/status
cargo build --release --locked --target-dir target

temporary="${install_dir}/.status.$$"
mkdir -p "${install_dir}"
trap 'rm -f "${temporary}"' EXIT HUP INT TERM

install -m 755 target/release/status "${temporary}"
if command -v codesign >/dev/null 2>&1; then
    codesign --force --sign - "${temporary}"
fi
mv -f "${temporary}" "${destination}"
link="${install_dir}/st"
target=$(readlink "${link}" || :)
if { [ -e "${link}" ] || [ -L "${link}" ]; } && [ "${target}" != status ] && [ "${target}" != "${destination}" ]; then
    echo "install: ${link} is another program and was left alone; for the short name, remove it and run this again, or: alias st=status" >&2
else
    ln -sf status "${link}"
fi
if [ "$(uname -s)" = Darwin ] && { [ -x /Applications/cmux.app/Contents/Resources/bin/cmux ] || command -v cmux >/dev/null 2>&1; }; then
    temporary="${install_dir}/.cmux-tab-open.$$"
    install -m 755 cmux-tab-open "${temporary}"
    mv -f "${temporary}" "${install_dir}/cmux-tab-open"
fi
trap - EXIT HUP INT TERM
case ":${PATH}:" in
    *:"${install_dir}":*) ;;
    *) echo "install: ${install_dir} is not on your PATH; add: export PATH=\"${install_dir}:\$PATH\"" ;;
esac
