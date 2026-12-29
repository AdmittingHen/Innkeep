#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
# Makes a small FAT USB-stick image holding a Windows answer file as
# autounattend.xml, which Windows Setup picks up by itself.
#   make-answer-disk.sh OUT.img [ANSWER.xml [FILE...]]
# FILEs go on the stick too (the answer file starts innkeep-agent.exe from
# it, when it's there). Needs mtools and dosfstools. Attach with
# --usb-disk OUT.img,ro.
set -e
out=$1
xml=${2:-$(dirname "$0")/autounattend-arm64.xml}
[ $# -ge 2 ] && shift 2 || shift $#
rm -f "$out"
truncate -s 32M "$out"
mkfs.vfat -n ANSWERS "$out" > /dev/null
mcopy -i "$out" "$xml" ::autounattend.xml
for f in "$@"; do
    mcopy -i "$out" "$f" "::$(basename "$f")"
done
mdir -i "$out" ::
