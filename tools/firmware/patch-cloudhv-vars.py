#!/usr/bin/env python3
"""Switches edk2's Cloud Hypervisor build (OvmfPkg/CloudHv) to keep UEFI
variables in Innkeep's host-side variable service, as edk2's QEMU_PV_VARS
option does for the main OVMF build: the flash/RAM variable drivers are
replaced by VirtMmCommunicationDxe + VariableSmmRuntimeDxe.

    patch-cloudhv-vars.py <edk2-dir>
"""
import re
import sys

root = sys.argv[1]
dsc_path = f"{root}/OvmfPkg/CloudHv/CloudHvX64.dsc"
fdf_path = f"{root}/OvmfPkg/CloudHv/CloudHvX64.fdf"


def edit(path, fn):
    with open(path, newline="") as f:
        text = f.read()
    new = fn(text)
    if new == text:
        sys.exit(f"patch-cloudhv-vars.py: nothing changed in {path}")
    with open(path, "w", newline="") as f:
        f.write(new)


def dsc(text):
    nl = "\r\n" if "\r\n" in text else "\n"
    # Variable driver stack (non-SMM) -> host variable service.
    text, n = re.subn(
        r"(  # Variable driver stack \(non-SMM\)\r?\n  #\r?\n).*?(\r?\n!endif)",
        lambda m: "  # Variable driver stack (Innkeep host-side variable service)" + nl
        + "  #" + nl
        + "  OvmfPkg/VirtMmCommunicationDxe/VirtMmCommunication.inf" + nl
        + "  MdeModulePkg/Universal/Variable/RuntimeDxe/VariableSmmRuntimeDxe.inf"
        + m.group(2),
        text,
        count=1,
        flags=re.S,
    )
    assert n == 1, "dsc variable stack not found"
    # Feature flags: require the service; no runtime cache.
    text, n = re.subn(
        r"(\[PcdsFeatureFlag\]\r?\n)",
        lambda m: m.group(1)
        + "  gUefiOvmfPkgTokenSpaceGuid.PcdQemuVarsRequire|TRUE" + nl
        + "  gEfiMdeModulePkgTokenSpaceGuid.PcdEnableVariableRuntimeCache|FALSE" + nl,
        text,
        count=1,
    )
    assert n == 1, "dsc [PcdsFeatureFlag] not found"
    # The SMM-only copy of the runtime cache flag would now be a duplicate.
    text = re.sub(
        r"(!if \$\(SMM_REQUIRE\) == TRUE\r?\n(?:.*\r?\n)*?)  gEfiMdeModulePkgTokenSpaceGuid\.PcdEnableVariableRuntimeCache\|FALSE\r?\n",
        r"\1",
        text,
        count=1,
    )
    return text


def fdf(text):
    nl = "\r\n" if "\r\n" in text else "\n"
    text, n = re.subn(
        r"#\r?\n# Variable driver stack \(non-SMM\)\r?\n#\r?\n(?:INF .*\r?\n)+",
        "#" + nl + "# Variable driver stack (Innkeep host-side variable service)" + nl + "#" + nl
        + "INF  OvmfPkg/VirtMmCommunicationDxe/VirtMmCommunication.inf" + nl
        + "INF  MdeModulePkg/Universal/Variable/RuntimeDxe/VariableSmmRuntimeDxe.inf" + nl,
        text,
        count=1,
    )
    assert n == 1, "fdf variable stack not found"
    # The flash driver no longer runs first.
    text, n = re.subn(
        r"!if \$\(SMM_REQUIRE\) == FALSE\r?\n  INF  OvmfPkg/QemuFlashFvbServicesRuntimeDxe/FvbServicesRuntimeDxe\.inf\r?\n!endif\r?\n",
        "",
        text,
        count=1,
    )
    assert n == 1, "fdf APRIORI flash driver not found"
    return text


edit(dsc_path, dsc)
edit(fdf_path, fdf)
print("patched", dsc_path, "and", fdf_path)
