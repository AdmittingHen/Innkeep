#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
# Makes a small FAT USB-stick image holding a Windows answer file as
# autounattend.xml, which Windows Setup picks up by itself.
#   make-answer-disk.sh OUT.img [ANSWER.xml]
# Needs mtools and dosfstools. Attach with --usb-disk OUT.img,ro.
set -e
out=$1
xml=${2:-$(dirname "$0")/autounattend-arm64.xml}
rm -f "$out"
truncate -s 8M "$out"
mkfs.vfat -n ANSWERS "$out" > /dev/null
mcopy -i "$out" "$xml" ::autounattend.xml
mdir -i "$out" ::
