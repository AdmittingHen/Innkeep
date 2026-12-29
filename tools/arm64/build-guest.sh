#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Builds Innkeep's ARM64 test guest: a small Linux kernel (Image) and an
# initramfs with the nolibc test init.
#
#   tools/arm64/build-guest.sh OUT_DIR
#
# Needs an aarch64 cross compiler (apt install gcc-aarch64-linux-gnu flex
# bison bc libssl-dev libelf-dev). Set KSRC to an unpacked Linux source
# tree to skip the download, CROSS_COMPILE to change the compiler prefix
# (empty on an ARM64 host), and EXTRA_CONFIG to add a config fragment
# (tools/arm64/kvm-host.config makes a kernel that can run KVM guests).
set -eu
out=$(realpath -m "$1")
here=$(cd "$(dirname "$0")" && pwd)
version=6.8
mkdir -p "$out"
if [ -z "${KSRC:-}" ]; then
    KSRC="$out/linux-$version"
    if [ ! -d "$KSRC" ]; then
        curl -fsSL "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-$version.tar.xz" | tar -xJ -C "$out"
    fi
fi
cross=${CROSS_COMPILE-aarch64-linux-gnu-}
build="$out/kbuild"
make -s -C "$KSRC" ARCH=arm64 CROSS_COMPILE=$cross O="$build" tinyconfig
"$KSRC/scripts/kconfig/merge_config.sh" -m -O "$build" "$build/.config" "$here/kernel.config" ${EXTRA_CONFIG:-} > /dev/null
make -s -C "$KSRC" ARCH=arm64 CROSS_COMPILE=$cross O="$build" olddefconfig
make -s -C "$KSRC" ARCH=arm64 CROSS_COMPILE=$cross O="$build" -j"$(nproc)" Image
cp "$build/arch/arm64/boot/Image" "$out/Image"
nolibc="$KSRC/tools/include/nolibc"
${cross}gcc -static -nostdlib -fno-stack-protector -mgeneral-regs-only -mno-outline-atomics -Os \
    -I "$nolibc" -include "$nolibc/nolibc.h" -o "$out/init" "$here/init.c" -lgcc
${cross}gcc -static -nostdlib -fno-stack-protector -mgeneral-regs-only -mno-outline-atomics -O2 \
    -I "$nolibc" -include "$nolibc/nolibc.h" -o "$out/cputest" "$here/cputest.c" -lgcc
${cross}gcc -static -nostdlib -ffreestanding -fno-math-errno -fno-stack-protector -mno-outline-atomics -O2 \
    -ftree-vectorize -I "$nolibc" -include "$nolibc/nolibc.h" -o "$out/fptest" "$here/fptest.c" -lgcc
${cross}gcc -static -nostdlib -fno-stack-protector -mno-outline-atomics -O2 \
    -I "$nolibc" -include "$nolibc/nolibc.h" -o "$out/insnfuzz" "$here/insnfuzz.c" -lgcc
python3 "$here/../test-initramfs/mkcpio.py" "$out/init" "$out/initramfs.cpio" "$out/cputest" "$out/fptest" "$out/insnfuzz"
echo "built $out/Image and $out/initramfs.cpio"
