#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Builds edk2's ArmVirtQemu firmware (AAVMF) for Innkeep's ARM64 board,
# with Secure Boot and TPM 2.0, and with its plain framebuffer (ramfb,
# which Windows on Arm draws on) offering sizes up to 2560x1600 and starting
# in the one `innkeep boot --resolution` / `innkeep modify --resolution`
# saved. Output, in the given directory (default: current dir):
#   AAVMF_CODE.fd, AAVMF_VARS.fd          the firmware and blank variables;
#   AAVMF_CODE.ms.fd, AAVMF_VARS.ms.fd    the same firmware, and variables
#                                         with Microsoft's Secure Boot keys
#                                         (needs virt-fw-vars: pip install
#                                         virt-firmware), as Windows needs.
# Innkeep looks for these in its data folder's firmware/arm64.
#
#   tools/firmware/build-aavmf.sh [output-dir]
#
# Needs: git, gcc (on ARM64 hosts) or an aarch64-linux-gnu cross compiler,
# make, iasl (acpica-tools), uuid-dev, python3.
set -euo pipefail

# 2024.02, as Ubuntu 24.04 ships: later releases fault in PEI when a TPM
# (CRB) is present on this board, which is still to be looked into.
EDK2_TAG="${EDK2_TAG:-edk2-stable202402}"
BUILD_TYPE="${BUILD_TYPE:-RELEASE}"
OUT="$(realpath "${1:-.}")"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
WORK="${WORK:-$(mktemp -d)}"

if [ ! -d "$WORK/edk2" ]; then
    git clone -q --depth 1 --branch "$EDK2_TAG" https://github.com/tianocore/edk2.git "$WORK/edk2"
    # (Not the unit-test submodules: one of them has moved away.)
    git -C "$WORK/edk2" -c submodule.UnitTestFrameworkPkg/Library/SubhookLib/subhook.update=none \
        -c submodule.UnitTestFrameworkPkg/Library/GoogleTestLib/googletest.update=none \
        submodule update -q --init --depth 1
fi
cd "$WORK/edk2"
git checkout -q -- OvmfPkg ArmVirtPkg
python3 "$SCRIPT_DIR/patch-ramfb.py" .

if [ "$(uname -m)" != aarch64 ]; then
    export GCC_AARCH64_PREFIX="${GCC_AARCH64_PREFIX:-aarch64-linux-gnu-}"
fi
# (Older BaseTools C needs pre-C23 rules: newer gcc defaults to C23.)
make -s -C BaseTools -j"$(nproc)" CC="gcc -std=gnu11" BUILD_CC="gcc -std=gnu11"
set +u
set --
# shellcheck disable=SC1091
. ./edksetup.sh >/dev/null
set -u
TOOLCHAIN=GCC
grep -q "^\*_GCC5_" Conf/tools_def.txt 2>/dev/null && ! grep -q "^\*_GCC_AARCH64_CC_PATH" Conf/tools_def.txt && TOOLCHAIN=GCC5
build -q -a AARCH64 -t "$TOOLCHAIN" -b "$BUILD_TYPE" -n "$(nproc)" -p ArmVirtPkg/ArmVirtQemu.dsc \
    -D TPM2_ENABLE=TRUE -D SECURE_BOOT_ENABLE=TRUE

# AARCH64 or AArch64, depending on the release.
FV="$(ls -d Build/ArmVirtQemu-*/"${BUILD_TYPE}_$TOOLCHAIN"/FV | head -1)"
mkdir -p "$OUT"
# The flash banks are 64 MiB each.
cp "$FV/QEMU_EFI.fd" "$OUT/AAVMF_CODE.fd" && truncate -s 64M "$OUT/AAVMF_CODE.fd"
cp "$FV/QEMU_VARS.fd" "$OUT/AAVMF_VARS.fd" && truncate -s 64M "$OUT/AAVMF_VARS.fd"
cp "$OUT/AAVMF_CODE.fd" "$OUT/AAVMF_CODE.ms.fd"
if command -v virt-fw-vars > /dev/null; then
    virt-fw-vars --input "$OUT/AAVMF_VARS.fd" --output "$OUT/AAVMF_VARS.ms.fd" \
        --enroll-generate "Innkeep VM" --secure-boot > /dev/null 2>&1
    truncate -s 64M "$OUT/AAVMF_VARS.ms.fd"
else
    echo "virt-fw-vars not found: no AAVMF_VARS.ms.fd (pip install virt-firmware)" >&2
    rm -f "$OUT/AAVMF_CODE.ms.fd"
fi
echo "firmware: $OUT/AAVMF_CODE.fd"
