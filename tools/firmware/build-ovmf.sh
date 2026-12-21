#!/usr/bin/env bash
# Builds edk2's Cloud Hypervisor firmware (OVMF CloudHvX64, PVH entry) with the
# QEMU video driver added, so firmware screens appear on Innkeep's Bochs
# display. Output: CLOUDHV.fd in the given directory (default: current dir).
#
#   tools/firmware/build-ovmf.sh [output-dir]
#
# Needs: git, gcc, make, nasm, iasl (acpica-tools), uuid-dev, python3.
set -euo pipefail

EDK2_TAG="${EDK2_TAG:-edk2-stable202611}"
OUT="$(realpath "${1:-.}")"
WORK="${WORK:-$(mktemp -d)}"

if [ ! -d "$WORK/edk2" ]; then
    git clone -q --depth 1 --branch "$EDK2_TAG" https://github.com/tianocore/edk2.git "$WORK/edk2"
    git -C "$WORK/edk2" submodule update -q --init --depth 1
fi
cd "$WORK/edk2"

# Add QemuVideoDxe next to the graphics console in both the platform
# description and the flash layout (idempotent).
if ! grep -q QemuVideoDxe OvmfPkg/CloudHv/CloudHvX64.dsc; then
    sed -i 's#^\(  MdeModulePkg/Universal/Console/GraphicsConsoleDxe/GraphicsConsoleDxe.inf {\)#  OvmfPkg/QemuVideoDxe/QemuVideoDxe.inf\n\1#' \
        OvmfPkg/CloudHv/CloudHvX64.dsc
    sed -i 's#^\(INF  MdeModulePkg/Universal/Console/GraphicsConsoleDxe/GraphicsConsoleDxe.inf\)#INF  OvmfPkg/QemuVideoDxe/QemuVideoDxe.inf\n\1#' \
        OvmfPkg/CloudHv/CloudHvX64.fdf
fi
grep -q QemuVideoDxe OvmfPkg/CloudHv/CloudHvX64.dsc
grep -q QemuVideoDxe OvmfPkg/CloudHv/CloudHvX64.fdf

make -s -C BaseTools -j"$(nproc)"
set +u
set --  # edksetup.sh reads the caller's arguments as its own options
# shellcheck disable=SC1091
. ./edksetup.sh >/dev/null
set -u
TOOLCHAIN=GCC
grep -q "^\*_GCC5_" Conf/tools_def.txt 2>/dev/null && ! grep -q "^\*_GCC_X64_CC_PATH" Conf/tools_def.txt && TOOLCHAIN=GCC5
build -q -a X64 -t "$TOOLCHAIN" -b RELEASE -n "$(nproc)" -p OvmfPkg/CloudHv/CloudHvX64.dsc

mkdir -p "$OUT"
cp "Build/CloudHvX64/RELEASE_$TOOLCHAIN/FV/CLOUDHV.fd" "$OUT/CLOUDHV.fd"
echo "firmware: $OUT/CLOUDHV.fd"
