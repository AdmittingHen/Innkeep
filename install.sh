#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Innkeep installer for Linux and macOS. Builds from source.
#
#   curl -fsSL https://raw.githubusercontent.com/AdmittingHen/Innkeep/main/install.sh | sh
#   ./install.sh                 (from a checkout: builds that checkout)
#   ./install.sh --uninstall
#
# What it does:
#   1. Checks for git and a C linker; offers to install them if missing.
#   2. Installs Rust with rustup if `cargo` is missing.
#   3. Gets the source (this checkout, or clones/updates ~/.local/src/Innkeep).
#   4. Builds and installs the `innkeep` command and the `innkeep-manager`
#      app into ~/.cargo/bin.
#   5. Puts the UEFI firmware (for Windows and other UEFI guests, x86 and
#      ARM64) in Innkeep's data folder: downloaded from the latest release,
#      or built from source with --build-firmware.
#   6. On Linux, checks that KVM is usable and offers to fix permissions.
#
# Options and environment:
#   --yes, -y         answer yes to every question (for scripts and CI)
#   --uninstall       remove the `innkeep` command
#   --agent           inside a VM: install only the guest agent (clipboard
#                     sharing, screen resizing) and start it with each login
#   --build-firmware  build the UEFI firmware from source (edk2; takes a
#                     while) instead of downloading the release's build
#   --no-firmware     leave the firmware alone
#   INNKEEP_SRC       where to clone the source (default ~/.local/src/Innkeep)
#   INNKEEP_REF       branch or tag to build (default main)

set -eu

REPO_URL="https://github.com/AdmittingHen/Innkeep.git"
SRC_DIR="${INNKEEP_SRC:-$HOME/.local/src/Innkeep}"
REF="${INNKEEP_REF:-main}"
ASSUME_YES=0
UNINSTALL=0
AGENT=0
FIRMWARE=download

for arg in "$@"; do
    case "$arg" in
        -y|--yes) ASSUME_YES=1 ;;
        --uninstall) UNINSTALL=1 ;;
        --agent) AGENT=1 ;;
        --build-firmware) FIRMWARE=build ;;
        --no-firmware) FIRMWARE=none ;;
        -h|--help) sed -n '2,28p' "$0" 2>/dev/null | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown option: $arg" >&2; exit 2 ;;
    esac
done

if [ -t 2 ]; then B='\033[1;34m' Y='\033[1;33m' R='\033[1;31m' N='\033[0m'; else B='' Y='' R='' N=''; fi
say()  { printf "${B}==>${N} %s\n" "$*"; }
warn() { printf "${Y}warning:${N} %s\n" "$*" >&2; }
die()  { printf "${R}error:${N} %s\n" "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

# Ask a yes/no question. Works when this script is piped into `sh`
# by reading the answer from the terminal instead of stdin.
ask() {
    [ "$ASSUME_YES" = 1 ] && return 0
    if [ -r /dev/tty ] && [ -w /dev/tty ]; then
        printf '%s [y/N] ' "$1" > /dev/tty
        read -r reply < /dev/tty || return 1
        case "$reply" in [yY]|[yY][eE][sS]) return 0 ;; esac
        return 1
    fi
    return 1
}

# Run a command as root, using sudo when not already root.
as_root() {
    if [ "$(id -u)" = 0 ]; then "$@"; elif have sudo; then sudo "$@"; else
        die "need root to run: $* (install sudo or run as root)"
    fi
}

OS="$(uname -s)"
case "$OS" in
    Linux|Darwin) ;;
    *) die "unsupported OS: $OS (on Windows, use install.ps1)" ;;
esac

# Make an existing rustup install visible even if this shell hasn't loaded it.
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"

if [ "$UNINSTALL" = 1 ]; then
    if have cargo && cargo install --list | grep -q '^innkeep-cli '; then
        cargo uninstall innkeep-cli
        cargo install --list | grep -q '^innkeep-manager ' && cargo uninstall innkeep-manager
        rm -f "$HOME/.local/share/applications/innkeep.desktop"
        say "innkeep removed. The source in $SRC_DIR was left in place."
    else
        say "innkeep is not installed through cargo; nothing to do."
    fi
    exit 0
fi

# ---- 1. System packages ------------------------------------------------------

install_system_packages() {
    # $@ = generic names: git cc curl
    if [ "$OS" = Darwin ]; then
        say "Installing the Xcode Command Line Tools (provides git and the C linker)."
        xcode-select --install 2>/dev/null || true
        die "finish the Command Line Tools installer window, then run this script again."
    fi
    if have apt-get; then
        cmd="apt-get install -y git build-essential curl"; pre="apt-get update"
    elif have dnf; then
        cmd="dnf install -y git gcc curl"; pre=""
    elif have pacman; then
        cmd="pacman -S --needed --noconfirm git base-devel curl"; pre=""
    elif have zypper; then
        cmd="zypper install -y git gcc curl"; pre=""
    elif have apk; then
        cmd="apk add git build-base curl"; pre=""
    else
        die "could not find a package manager; install $* yourself and run this again."
    fi
    if ask "Install missing tools ($*) with: sudo $cmd ?"; then
        [ -n "$pre" ] && as_root $pre
        as_root $cmd
    else
        die "missing $*; install them and run this again."
    fi
}

missing=""
have git || missing="$missing git"
{ have cc || have gcc || have clang; } || missing="$missing cc"
{ have cargo || have curl; } || missing="$missing curl"
if [ -n "$missing" ]; then
    install_system_packages $missing
fi
if [ "$OS" = Darwin ] && ! xcode-select -p >/dev/null 2>&1; then
    install_system_packages "Command Line Tools"
fi

# ---- 2. Rust -----------------------------------------------------------------

if ! have cargo; then
    say "Rust is not installed. Installing it with rustup (https://rustup.rs) into ~/.cargo."
    ask "Continue?" || die "Rust is required. Install it from https://rustup.rs and run this again."
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
    . "$HOME/.cargo/env"
fi
say "Using $(cargo --version)"

# ---- 3. Source ---------------------------------------------------------------

script_dir=""
case "$0" in
    */*) script_dir="$(cd "$(dirname "$0")" && pwd)" ;;
esac
if [ -n "$script_dir" ] && [ -f "$script_dir/crates/innkeep-cli/Cargo.toml" ]; then
    SRC="$script_dir"
    say "Building the checkout in $SRC"
else
    SRC="$SRC_DIR"
    if [ -d "$SRC/.git" ]; then
        say "Updating $SRC"
        git -C "$SRC" fetch --depth 1 origin "$REF"
        git -C "$SRC" checkout -q FETCH_HEAD
    else
        say "Downloading the source to $SRC"
        mkdir -p "$(dirname "$SRC")"
        git clone --depth 1 --branch "$REF" "$REPO_URL" "$SRC"
    fi
fi

# ---- 4. Build and install -----------------------------------------------------

if [ "$AGENT" = 1 ]; then
    say "Building the Innkeep guest agent"
    cargo install --locked --path "$SRC/crates/innkeep-agent" --force
    as_root "$HOME/.cargo/bin/innkeep-agent" install
    say "Done. Log out and back in (or run innkeep-agent) to share the clipboard with the host."
    exit 0
fi

say "Building Innkeep (the first build takes a minute or two)"
cargo install --locked --path "$SRC/crates/innkeep-cli" --force
say "Building the Innkeep manager app"
cargo install --locked --path "$SRC/crates/innkeep-manager" --force

BIN="$HOME/.cargo/bin/innkeep"
[ -x "$BIN" ] || BIN="$(command -v innkeep || true)"
[ -n "$BIN" ] || die "build finished but the innkeep command was not found"

# A menu entry for the manager app.
if [ "$OS" = Linux ] && [ -x "$HOME/.cargo/bin/innkeep-manager" ]; then
    mkdir -p "$HOME/.local/share/applications"
    cat > "$HOME/.local/share/applications/innkeep.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=Innkeep
Comment=Create and run virtual machines
Exec=$HOME/.cargo/bin/innkeep-manager
Icon=computer
Categories=System;Emulator;
DESKTOP
fi

# ---- 5. UEFI firmware ------------------------------------------------------------

if [ -n "${INNKEEP_HOME:-}" ]; then DATA="$INNKEEP_HOME"
elif [ "$OS" = Darwin ]; then DATA="$HOME/Library/Application Support/Innkeep"
else DATA="${XDG_DATA_HOME:-$HOME/.local/share}/innkeep"; fi
FW="$DATA/firmware"

build_firmware() {
    say "Building the UEFI firmware from source (edk2)"
    if have apt-get; then
        pkgs="build-essential uuid-dev nasm acpica-tools python3 python3-pip"
        [ "$(uname -m)" = aarch64 ] || pkgs="$pkgs gcc-aarch64-linux-gnu"
        ask "Install the tools it needs with: sudo apt-get install -y $pkgs ?" && as_root apt-get install -y $pkgs
    elif have dnf; then
        pkgs="gcc make libuuid-devel nasm acpica-tools python3 python3-pip"
        [ "$(uname -m)" = aarch64 ] || pkgs="$pkgs gcc-aarch64-linux-gnu"
        ask "Install the tools it needs with: sudo dnf install -y $pkgs ?" && as_root dnf install -y $pkgs
    fi
    have virt-fw-vars || pip3 install --user -q virt-firmware 2>/dev/null \
        || pip3 install --user --break-system-packages -q virt-firmware 2>/dev/null \
        || warn "couldn't install virt-firmware: no Secure Boot key templates"
    PATH="$HOME/.local/bin:$PATH"
    work="$(mktemp -d)"
    WORK="$work/x86" "$SRC/tools/firmware/build-ovmf.sh" "$FW" || warn "the x86 firmware build failed"
    WORK="$work/arm" "$SRC/tools/firmware/build-aavmf.sh" "$FW/arm64" || warn "the ARM64 firmware build failed"
    rm -rf "$work"
}

download_firmware() {
    url="https://github.com/AdmittingHen/Innkeep/releases/latest/download/innkeep-firmware.tar.gz"
    say "Downloading the UEFI firmware from the latest release"
    tmp="$(mktemp -d)"
    if curl -fsSL -o "$tmp/fw.tar.gz" "$url" && mkdir -p "$FW" && tar -xzf "$tmp/fw.tar.gz" -C "$FW"; then
        rm -rf "$tmp"
        return 0
    fi
    rm -rf "$tmp"
    return 1
}

case "$FIRMWARE" in
    none) ;;
    build) build_firmware ;;
    download)
        if [ -f "$FW/CLOUDHV.fd" ] && [ -f "$FW/arm64/AAVMF_CODE.fd" ]; then
            say "UEFI firmware already in $FW (--build-firmware rebuilds it)"
        elif ! download_firmware; then
            warn "no firmware download available yet."
            if ask "Build the UEFI firmware from source now (needs a C compiler and ~15 minutes)?"; then
                build_firmware
            else
                warn "UEFI guests (Windows, most ISOs) need it: run this again with --build-firmware."
            fi
        fi
        ;;
esac
[ -f "$FW/CLOUDHV.fd" ] && say "x86 UEFI firmware: $FW/CLOUDHV.fd"
[ -f "$FW/arm64/AAVMF_CODE.fd" ] && say "ARM64 UEFI firmware: $FW/arm64/AAVMF_CODE.fd"
if [ "$OS" = Linux ] && ! have swtpm; then
    warn "swtpm isn't installed: VMs with a TPM (Windows 11) need it (apt install swtpm, dnf install swtpm)."
fi

# ---- 6. KVM (Linux) -------------------------------------------------------------

if [ "$OS" = Linux ]; then
    if [ ! -e /dev/kvm ]; then
        warn "/dev/kvm is missing, so only the (slower) emulator backend will work."
        warn "Enable VT-x/AMD-V in your firmware settings, or set the VM's CPU type to 'host' under Proxmox."
    elif [ ! -r /dev/kvm ] || [ ! -w /dev/kvm ]; then
        warn "You don't have permission to use /dev/kvm."
        if getent group kvm >/dev/null 2>&1 && ask "Add $(id -un) to the kvm group?"; then
            as_root usermod -aG kvm "$(id -un)"
            say "Done. Log out and back in for it to take effect."
        fi
    fi
fi

# ---- Done ------------------------------------------------------------------------

say "Installed: $BIN"
"$BIN" backends || true
case ":$PATH:" in
    *":$HOME/.cargo/bin:"*) ;;
    *) warn "~/.cargo/bin is not on your PATH yet. Open a new terminal, or run: . \"\$HOME/.cargo/env\"" ;;
esac
say "Try it:  innkeep run --demo, or open the app: innkeep-manager"
