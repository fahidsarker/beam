#!/bin/sh
# Updates beam to the latest release, where it is installed, and restarts it if it is running:
#
#   curl -fsSL https://raw.githubusercontent.com/fahidsarker/beam/main/update.sh | sh
#
# If beam isn't in your PATH or in ~/.local/bin, set BEAM_INSTALL_DIR to its folder.

set -eu

fail() {
    echo "error: $*" >&2
    exit 1
}

# In a function, so that nothing runs if the download of this script breaks off.
main() {
    if [ -n "${BEAM_INSTALL_DIR:-}" ]; then
        program=${BEAM_INSTALL_DIR%/}/beam
    else
        program=$(command -v beam) || program=$HOME/.local/bin/beam
    fi
    [ -x "$program" ] ||
        fail "beam isn't installed in ${program%/*}. Install it as described in https://github.com/fahidsarker/beam#install"
    installed=$("$program" --version)
    installed=${installed#beam }

    # This address leads to the one of the latest release, which ends with its tag.
    latest=$(curl -fsSLI -o /dev/null -w '%{url_effective}' https://github.com/fahidsarker/beam/releases/latest) ||
        fail "can't look up the latest release"
    case $latest in
        */tag/*) latest=${latest##*/} ;;
        *) fail "there is no release yet" ;;
    esac
    latest=${latest#v}
    # One that was built from the source can be newer than the release.
    newest=$(printf '%s\n' "$installed" "$latest" | sort -V | tail -n 1)
    if [ "$installed" = "$newest" ]; then
        echo "beam $installed is up to date. The latest release is $latest."
        return
    fi

    echo "Updating beam from $installed to $latest."
    script=$(curl -fsSL https://raw.githubusercontent.com/fahidsarker/beam/main/install.sh) ||
        fail "can't download the installer"
    BEAM_INSTALL_DIR=${program%/*} sh -c "$script"
}

main
