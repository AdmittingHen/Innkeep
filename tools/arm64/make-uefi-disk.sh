#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Builds a disk that boots the way an installed ARM64 distro does: UEFI
# firmware finds EFI/BOOT/BOOTAA64.EFI (GRUB) on a FAT file system, and
# GRUB loads a Linux kernel and initramfs through the kernel's EFI stub.
#
#   tools/arm64/make-uefi-disk.sh GRUB_ARM64_EFI_DIR KERNEL INITRD OUT.img
#
# GRUB_ARM64_EFI_DIR is GRUB's arm64-efi module directory (Debian/Ubuntu
# package grub-efi-arm64-bin); KERNEL may be gzip-compressed (vmlinuz).
# Needs grub-mkimage (grub-common) and mtools.
set -eu
grubdir=$1 kernel=$2 initrd=$3 out=$4
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
if gzip -t "$kernel" 2>/dev/null; then
    gunzip -c "$kernel" > "$tmp/Image"
else
    cp "$kernel" "$tmp/Image"
fi
cat > "$tmp/grub.cfg" <<'CFG'
set timeout=0
terminal_output console
menuentry 'Linux' {
    echo 'GRUB: loading Linux'
    linux /Image console=ttyAMA0 panic=-1
    initrd /initrd
}
CFG
grub-mkimage -O arm64-efi -d "$grubdir" -p /EFI/BOOT -o "$tmp/BOOTAA64.EFI" \
    part_gpt part_msdos fat normal linux configfile echo boot search search_fs_file
size=$(( ($(stat -c %s "$tmp/Image") + $(stat -c %s "$initrd")) / 1048576 + 16 ))
rm -f "$out"
truncate -s "${size}M" "$out"
mformat -i "$out" -F -v UEFIBOOT ::
mmd -i "$out" ::/EFI ::/EFI/BOOT
mcopy -i "$out" "$tmp/BOOTAA64.EFI" "$tmp/grub.cfg" ::/EFI/BOOT/
mcopy -i "$out" "$tmp/Image" ::/Image
mcopy -i "$out" "$initrd" ::/initrd
echo "built $out (${size} MiB)"
