/** @file
  Finds the UEFI variable service for Innkeep: at a fixed address, instead
  of through QEMU's fw_cfg "etc/hardware-info" (Innkeep has no fw_cfg).
  Replaces OvmfPkg/VirtMmCommunicationDxe/QemuHwInfo.c in Innkeep's build.

  SPDX-License-Identifier: BSD-2-Clause-Patent
**/

#include <Library/DebugLib.h>

#include "VirtMmCommunication.h"

/* Must match innkeep_core::uefivars::UEFI_VARS_BASE. */
#define INNKEEP_UEFI_VARS_BASE  0xFEF00000ULL

EFI_STATUS
EFIAPI
VirtMmHwFind (
  VOID
  )
{
  mUefiVarsAddr = INNKEEP_UEFI_VARS_BASE;
  DEBUG ((DEBUG_INFO, "%a: Innkeep uefi vars mmio @ 0x%lx\n", __func__, mUefiVarsAddr));
  return EFI_SUCCESS;
}
