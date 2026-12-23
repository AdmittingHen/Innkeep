#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# A disk for checking Secure Boot: Microsoft-signed shim, which starts
# Canonical-signed GRUB, which prints SECURE-BOOT-GRUB-OK and powers off.
# With Microsoft's keys enrolled (AAVMF_VARS.ms.fd) the firmware runs it.
#
#   tools/arm64/make-secureboot-disk.sh SIGNED_DIR OUT.img
#
# SIGNED_DIR holds shimaa64.efi and grubaa64.efi (tools/arm64/fetch-ubuntu.sh
# puts them in OUT_DIR/signed). Needs mtools.
set -eu
signed=$1 out=$2
cfg=$(mktemp)
trap 'rm -f "$cfg"' EXIT
printf 'echo SECURE-BOOT-GRUB-OK\nhalt\n' > "$cfg"
rm -f "$out"
truncate -s 64M "$out"
mformat -i "$out" -F -v SBTEST ::
mmd -i "$out" ::/EFI ::/EFI/BOOT ::/EFI/ubuntu
mcopy -i "$out" "$signed/shimaa64.efi" ::/EFI/BOOT/BOOTAA64.EFI
mcopy -i "$out" "$signed/grubaa64.efi" ::/EFI/BOOT/grubaa64.efi
mcopy -i "$out" "$cfg" ::/EFI/ubuntu/grub.cfg
mcopy -i "$out" "$cfg" ::/EFI/BOOT/grub.cfg
echo "built $out"
