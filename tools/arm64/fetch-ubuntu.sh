#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Fetches Ubuntu 24.04's ARM64 kernel and a static busybox from
# ports.ubuntu.com and builds an initramfs that runs ubuntu-init.sh:
#
#   tools/arm64/fetch-ubuntu.sh OUT_DIR    ->  OUT_DIR/vmlinuz, OUT_DIR/initramfs.cpio,
#                                             OUT_DIR/grub (GRUB's arm64-efi modules),
#                                             OUT_DIR/signed (signed shim and GRUB)
set -eu
out=$(realpath -m "$1")
here=$(cd "$(dirname "$0")" && pwd)
mirror=http://ports.ubuntu.com/ubuntu-ports
mkdir -p "$out/debs" "$out/x" "$out/root"
index() {
    for suite in noble-updates noble; do
        curl -fsSL "$mirror/dists/$suite/$1/binary-arm64/Packages.gz" | gunzip
    done
}
index main > "$out/Packages"
field() { # package field
    awk -v p="$1" -v f="$2" '$1=="Package:"{cur=$2} cur==p && $1==f":"{print $2; exit}' "$out/Packages"
}
kernel=$(awk '$1=="Package:"{cur=$2} cur=="linux-image-generic" && $1=="Depends:"{print; exit}' "$out/Packages" |
    grep -o 'linux-image-[0-9][0-9.-]*-generic' | head -1)
for pkg in "$kernel" busybox-static grub-efi-arm64-bin shim-signed grub-efi-arm64-signed; do
    curl -fsSL "$mirror/$(field "$pkg" Filename)" -o "$out/debs/$pkg.deb"
    dpkg-deb -x "$out/debs/$pkg.deb" "$out/x"
done
cp "$out"/x/boot/vmlinuz-* "$out/vmlinuz"
cp "$out/x/usr/bin/busybox" "$out/root/busybox"
rm -rf "$out/grub"
cp -r "$out/x/usr/lib/grub/arm64-efi" "$out/grub"
# Secure Boot: Microsoft-signed shim, Canonical-signed GRUB.
mkdir -p "$out/signed"
cp "$out/x/usr/lib/shim/shimaa64.efi.dualsigned" "$out/signed/shimaa64.efi"
cp "$out/x/usr/lib/grub/arm64-efi-signed/grubaa64.efi.signed" "$out/signed/grubaa64.efi"
cp "$here/ubuntu-init.sh" "$out/root/init"
chmod +x "$out/root/init"
python3 "$here/../test-initramfs/mkcpio.py" "$out/root/init" "$out/initramfs.cpio" "$out/root/busybox"
echo "fetched $kernel"
