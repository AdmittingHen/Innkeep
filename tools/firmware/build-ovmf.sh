#!/usr/bin/env bash
# Builds edk2's Cloud Hypervisor firmware (OVMF CloudHvX64, PVH entry) with
# drivers added for Innkeep's devices:
#   - QemuVideoDxe: firmware screens on the Bochs display;
#   - VirtioInputDxe: keyboard (and tablet) in firmware menus;
# TPM 2.0 support (measured boot) and Secure Boot switched on; and UEFI
# variables kept by Innkeep's variable service (--efi-vars), which checks
# the signatures on Secure Boot key changes on the host side.
# Output: CLOUDHV.fd in the given directory (default: current dir).
#
#   tools/firmware/build-ovmf.sh [output-dir]
#
# Needs: git, gcc, make, nasm, iasl (acpica-tools), uuid-dev, python3.
set -euo pipefail

EDK2_TAG="${EDK2_TAG:-edk2-stable202611}"
# RELEASE, or DEBUG for a firmware that logs to port 0x402 (innkeep
# --firmware-log); the DEBUG build is written as CLOUDHV-DEBUG.fd.
BUILD_TYPE="${BUILD_TYPE:-RELEASE}"
OUT="$(realpath "${1:-.}")"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
WORK="${WORK:-$(mktemp -d)}"

if [ ! -d "$WORK/edk2" ]; then
    git clone -q --depth 1 --branch "$EDK2_TAG" https://github.com/tianocore/edk2.git "$WORK/edk2"
    git -C "$WORK/edk2" submodule update -q --init --depth 1
fi
cd "$WORK/edk2"
# Start from clean sources (patches below assume them).
git checkout -q -- OvmfPkg

# Add each driver next to the graphics console in both the platform
# description and the flash layout (idempotent).
add_driver() {
    local inf="$1"
    if ! grep -q "$inf" OvmfPkg/CloudHv/CloudHvX64.dsc; then
        sed -i "s#^\(  MdeModulePkg/Universal/Console/GraphicsConsoleDxe/GraphicsConsoleDxe.inf {\)#  $inf\n\1#" \
            OvmfPkg/CloudHv/CloudHvX64.dsc
        sed -i "s#^\(INF  MdeModulePkg/Universal/Console/GraphicsConsoleDxe/GraphicsConsoleDxe.inf\)#INF  $inf\n\1#" \
            OvmfPkg/CloudHv/CloudHvX64.fdf
    fi
    grep -q "$inf" OvmfPkg/CloudHv/CloudHvX64.dsc
    grep -q "$inf" OvmfPkg/CloudHv/CloudHvX64.fdf
}
# UEFI variables: kept by Innkeep's host-side variable service (the guest
# can't write the store directly, so Secure Boot keys are protected without
# SMM). The firmware finds the service at a fixed address.
python3 "$SCRIPT_DIR/patch-cloudhv-vars.py" .
cp "$SCRIPT_DIR/InnkeepHwInfo.c" OvmfPkg/VirtMmCommunicationDxe/QemuHwInfo.c

add_driver OvmfPkg/QemuVideoDxe/QemuVideoDxe.inf
add_driver OvmfPkg/VirtioInputDxe/VirtioInput.inf
add_driver OvmfPkg/VirtioGpuDxe/VirtioGpu.inf

make -s -C BaseTools -j"$(nproc)"
set +u
set --  # edksetup.sh reads the caller's arguments as its own options
# shellcheck disable=SC1091
. ./edksetup.sh >/dev/null
set -u
TOOLCHAIN=GCC
grep -q "^\*_GCC5_" Conf/tools_def.txt 2>/dev/null && ! grep -q "^\*_GCC_X64_CC_PATH" Conf/tools_def.txt && TOOLCHAIN=GCC5
build -q -a X64 -t "$TOOLCHAIN" -b "$BUILD_TYPE" -n "$(nproc)" -p OvmfPkg/CloudHv/CloudHvX64.dsc \
    -D TPM2_ENABLE=TRUE -D SECURE_BOOT_ENABLE=TRUE

mkdir -p "$OUT"
NAME=CLOUDHV.fd
[ "$BUILD_TYPE" = DEBUG ] && NAME=CLOUDHV-DEBUG.fd
cp "Build/CloudHvX64/${BUILD_TYPE}_$TOOLCHAIN/FV/CLOUDHV.fd" "$OUT/$NAME"
echo "firmware: $OUT/$NAME"
"$SCRIPT_DIR/make-vars.sh" "$OUT"
