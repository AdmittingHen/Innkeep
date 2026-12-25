#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
# Builds tools/arm64/mmutest.S into a bootable ARM64 Image: build-mmutest.sh OUT
set -e
out=${1:-mmutest.img}
dir=$(mktemp -d)
aarch64-linux-gnu-as -o "$dir/t.o" "$(dirname "$0")/mmutest.S"
aarch64-linux-gnu-ld -Ttext=0x40280000 -o "$dir/t.elf" "$dir/t.o"
aarch64-linux-gnu-objcopy -O binary "$dir/t.elf" "$out"
rm -rf "$dir"
