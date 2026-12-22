#!/usr/bin/env bash
# Builds edk2's Cloud Hypervisor firmware (OVMF CloudHvX64, PVH entry) with
# drivers added for Innkeep's devices:
#   - QemuVideoDxe: firmware screens on the Bochs display;
#   - VirtioInputDxe: keyboard (and tablet) in firmware menus;
# TPM 2.0 support (measured boot) and Secure Boot switched on; and UEFI variables kept in a
# CFI flash chip at 0xFFC00000 (Innkeep's --efi-vars file), so boot entries
# and settings survive restarts. Without --efi-vars the firmware falls back
# to variables in RAM, as before.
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
# Variable flash: the Cloud Hypervisor image has no variable region and
# keeps variables in RAM. Point the variable store at its own flash chip
# (where QEMU puts flash) and make the flash driver address that chip
# rather than the boot image.
VARS_FLASH_BASE=0xFFC00000
sed -i "s#^SET gUefiOvmfPkgTokenSpaceGuid.PcdOvmfFlashNvStorageVariableBase = .*#SET gUefiOvmfPkgTokenSpaceGuid.PcdOvmfFlashNvStorageVariableBase = $VARS_FLASH_BASE#" \
    OvmfPkg/CloudHv/CloudHvDefines.fdf.inc
sed -i 's#mFlashBase   = (UINT8 \*)(UINTN)PcdGet32 (PcdOvmfFdBaseAddress);#mFlashBase   = (UINT8 *)(UINTN)PcdGet32 (PcdOvmfFlashNvStorageVariableBase);#' \
    OvmfPkg/QemuFlashFvbServicesRuntimeDxe/QemuFlash.c
sed -i 's#(UINT8 \*)FwVolHeader - PcdGet32 (PcdOvmfFdBaseAddress);#(UINT8 *)FwVolHeader - PcdGet32 (PcdOvmfFlashNvStorageVariableBase);#; s#BaseAddress = (UINTN)PcdGet32 (PcdOvmfFdBaseAddress);#BaseAddress = (UINTN)PcdGet32 (PcdOvmfFlashNvStorageVariableBase);#' \
    OvmfPkg/QemuFlashFvbServicesRuntimeDxe/FwBlockService.c
grep -q "PcdOvmfFlashNvStorageVariableBase = $VARS_FLASH_BASE" OvmfPkg/CloudHv/CloudHvDefines.fdf.inc
grep -q "mFlashBase   = (UINT8 \*)(UINTN)PcdGet32 (PcdOvmfFlashNvStorageVariableBase)" OvmfPkg/QemuFlashFvbServicesRuntimeDxe/QemuFlash.c
! grep -q "PcdGet32 (PcdOvmfFdBaseAddress)" OvmfPkg/QemuFlashFvbServicesRuntimeDxe/FwBlockService.c
grep -q "PcdOvmfFlashNvStorageVariableBase" OvmfPkg/QemuFlashFvbServicesRuntimeDxe/QemuFlash.c

# Secure Boot with variables in flash but without SMM: edk2 refuses this
# (halts), because the guest OS can then write the flash directly and
# could replace the Secure Boot keys. Innkeep has no SMM yet, so allow it
# with a warning: signature checks at boot work, but the key store isn't
# protected from a guest kernel that is already compromised. (Fix: SMM, or
# a host-side variable service.)
# (edk2 sources use CRLF line endings.)
perl -0pi -e 's/\r?\n\s*ASSERT \(FeaturePcdGet \(PcdSmmSmramRequire\) \|\| !FeaturePcdGet \(PcdSecureBootSupported\)\);\r?\n\s*CpuDeadLoop \(\);//' \
    OvmfPkg/QemuFlashFvbServicesRuntimeDxe/QemuFlash.c
if grep -q "CpuDeadLoop ();" OvmfPkg/QemuFlashFvbServicesRuntimeDxe/QemuFlash.c; then
    echo "build-ovmf.sh: the Secure Boot patch no longer applies" >&2
    exit 1
fi

add_driver OvmfPkg/QemuVideoDxe/QemuVideoDxe.inf
add_driver OvmfPkg/VirtioInputDxe/VirtioInput.inf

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
