#!/bin/sh
# Installs the latest release of beam, or replaces an older one:
#
#   curl -fsSL https://raw.githubusercontent.com/fahidsarker/beam/main/install.sh | sh
#
# It goes to ~/.local/bin, or to the folder in BEAM_INSTALL_DIR.

set -eu

releases=https://github.com/fahidsarker/beam/releases

fail() {
    echo "error: $*" >&2
    exit 1
}

# Prints the name of the system and the processor, as in the names of the downloads.
platform() {
    system=$(uname -s)
    processor=$(uname -m)
    case $system in
        Darwin)
            system=macos
            # A terminal that runs in Rosetta says x86_64 on Apple silicon too.
            if [ "$(sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ]; then
                processor=arm64
            fi
            ;;
        Linux) system=linux ;;
        *) fail "beam runs on macOS and Linux, but not on $system" ;;
    esac
    case $processor in
        arm64 | aarch64) processor=arm64 ;;
        x86_64 | amd64) processor=x86_64 ;;
        *) fail "there is no download for $processor processors. Build beam yourself: https://github.com/fahidsarker/beam#install" ;;
    esac
    echo "$system-$processor"
}

# Lets new terminals find programs in the folder, and says how to use it in this one.
add_to_path() {
    line="export PATH=\"$1:\$PATH\""
    shell=${SHELL:-}
    case ${shell##*/}-$(uname -s) in
        zsh-*) file=${ZDOTDIR:-$HOME}/.zshrc ;;
        bash-Linux) file=$HOME/.bashrc ;;
        *) file= ;;
    esac
    echo
    if [ -z "$file" ]; then
        echo "$1 is not in your PATH. Add it in the settings of your shell, for example with:"
    else
        if ! grep -qsxF "$line" "$file"; then
            printf '\n# Added by the installer of beam\n%s\n' "$line" >>"$file"
        fi
        echo "Added $1 to your PATH in $file. Open a new terminal, or run this in the open one:"
    fi
    echo "  $line"
}

# In a function, so that nothing runs if the download of this script breaks off.
main() {
    platform=$(platform)
    folder=${BEAM_INSTALL_DIR:-$HOME/.local/bin}
    case $folder in
        /*) ;;
        *) fail "BEAM_INSTALL_DIR has to be a full path, like /usr/local/bin" ;;
    esac
    folder=${folder%/}
    program=$folder/beam

    temp=$(mktemp -d)
    trap 'rm -rf "$temp"' EXIT
    echo "Downloading beam for $platform..."
    curl -fsSL "$releases/latest/download/beam-$platform.tar.gz" -o "$temp/beam.tar.gz" ||
        fail "can't download beam. If there is a new release, its files can take a few minutes. See $releases"
    tar -xzf "$temp/beam.tar.gz" -C "$temp" beam

    sudo=
    mkdir -p "$folder" 2>/dev/null || true
    if [ ! -w "$folder" ]; then
        echo "Only an administrator can change $folder."
        sudo=sudo
        $sudo mkdir -p "$folder"
    fi
    # First next to the old one, which stays if the new one doesn't work here. Replacing it in one
    # step also works while it is running.
    $sudo cp "$temp/beam" "$program.new"
    $sudo chmod 755 "$program.new"
    if ! version=$("$program.new" --version); then
        $sudo rm -f "$program.new"
        fail "the download doesn't run on this computer. On Linux, it needs glibc 2.28 or newer. Build beam yourself: https://github.com/fahidsarker/beam#install"
    fi
    is_new=yes
    running=
    if [ -x "$program" ]; then
        is_new=
        case $("$program" status 2>/dev/null) in
            "beam "*" is running (process "*) running=yes ;;
        esac
    fi
    $sudo mv -f "$program.new" "$program"
    echo "Installed $version in $program"

    if [ -n "$running" ]; then
        "$program" restart ||
            fail "$version is installed, but the old one may still be running. Restart it with: beam restart"
    fi
    case :$PATH: in
        *":$folder:"* | *":$folder/:"*)
            found=$(command -v beam)
            case $found in
                "$program" | "$folder//beam") ;;
                *) echo "Another beam comes first in your PATH: $found. Delete the one you don't need." ;;
            esac
            ;;
        *) add_to_path "$folder" ;;
    esac
    if [ -n "$is_new" ]; then
        echo
        echo "Set up this device with: beam setup"
    fi
}

main
