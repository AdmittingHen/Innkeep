#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-or-later
"""Patches edk2's QemuRamfbDxe (the plain framebuffer that Windows on Arm's
basic display driver keeps drawing on) to offer screen sizes up to
2560x1600 and to start in the one saved in the PlatformConfig variable
(OvmfPkg's platform settings; `innkeep boot --resolution` and `innkeep
modify --resolution` write it), instead of always 800x600.

    patch-ramfb.py EDK2_DIR
"""
import re
import sys

edk2 = sys.argv[1]
c_path = f"{edk2}/OvmfPkg/QemuRamfbDxe/QemuRamfb.c"
inf_path = f"{edk2}/OvmfPkg/QemuRamfbDxe/QemuRamfbDxe.inf"
def load(path):
    raw = open(path, newline="").read()
    return raw.replace("\r\n", "\n"), "\r\n" in raw


def save(path, text, crlf):
    open(path, "w", newline="").write(text.replace("\n", "\r\n") if crlf else text)


c, c_crlf = load(c_path)
inf, inf_crlf = load(inf_path)

if "InnkeepInitialMode" not in c:
    sizes = [(640, 480), (800, 600), (1024, 768), (1280, 720), (1280, 800), (1280, 1024),
             (1366, 768), (1440, 900), (1600, 900), (1600, 1200), (1680, 1050), (1920, 1080),
             (1920, 1200), (2560, 1440), (2560, 1600)]
    modes = ",".join(f"{{\n    0, {w}, {h},\n  }}" for w, h in sizes)
    c, n = re.subn(r"(STATIC EFI_GRAPHICS_OUTPUT_MODE_INFORMATION  mQemuRamfbModeInfo\[\] = \{)\n.*?\n\};",
                   lambda m: m.group(1) + "\n  " + modes + "\n};", c, count=1, flags=re.S)
    assert n == 1, "mode list not found"
    c = c.replace("#include <Guid/QemuRamfb.h>\n",
                  "#include <Guid/QemuRamfb.h>\n#include <Guid/OvmfPlatformConfig.h>\n"
                  "#include <Library/UefiRuntimeServicesTableLib.h>\n", 1)
    helper = '''
//
// Innkeep: the mode matching the resolution saved in PlatformConfig (two
// UINT32s first: width and height), else 800x600.
//
STATIC
UINT32
InnkeepInitialMode (
  VOID
  )
{
  UINT32      Saved[2];
  UINTN       Size;
  UINT8       Buffer[64];
  EFI_STATUS  Status;
  UINT32      Index;

  Size   = sizeof (Buffer);
  Status = gRT->GetVariable (L"PlatformConfig", &gOvmfPlatformConfigGuid, NULL, &Size, Buffer);
  if (EFI_ERROR (Status) || (Size < sizeof (Saved))) {
    return 1;
  }

  CopyMem (Saved, Buffer, sizeof (Saved));
  for (Index = 0; Index < ARRAY_SIZE (mQemuRamfbModeInfo); Index++) {
    if ((mQemuRamfbModeInfo[Index].HorizontalResolution == Saved[0]) &&
        (mQemuRamfbModeInfo[Index].VerticalResolution == Saved[1]))
    {
      return Index;
    }
  }

  return 1;
}
'''
    marker = "STATIC EFI_GRAPHICS_OUTPUT_PROTOCOL_MODE  mQemuRamfbMode = {"
    assert marker in c
    c = c.replace(marker, helper + "\n" + marker, 1)
    old = "  QemuRamfbGraphicsOutputSetMode (&mQemuRamfbGraphicsOutput, 1);"
    assert old in c
    c = c.replace(old, "  QemuRamfbGraphicsOutputSetMode (&mQemuRamfbGraphicsOutput, InnkeepInitialMode ());", 1)
    save(c_path, c, c_crlf)

if "UefiRuntimeServicesTableLib" not in inf:
    inf = inf.replace("  QemuFwCfgLib\n", "  QemuFwCfgLib\n  UefiRuntimeServicesTableLib\n", 1)
    inf = inf.replace("[Guids]\n  gQemuRamfbGuid\n", "[Guids]\n  gQemuRamfbGuid\n  gOvmfPlatformConfigGuid\n", 1)
    inf = re.sub(r"\[Depex\]\n  TRUE", "[Depex]\n  gEfiVariableArchProtocolGuid", inf, count=1)
    assert "gEfiVariableArchProtocolGuid" in inf
    save(inf_path, inf, inf_crlf)
print("patched QemuRamfbDxe")
