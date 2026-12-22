#!/usr/bin/env bash
# Writes UEFI variable store templates for Innkeep's firmware:
#   VARS-blank.fd       empty store (Secure Boot off)
#   VARS-secureboot.fd  Microsoft's Secure Boot keys (KEK and db: Windows
#                       and third-party UEFI CAs, 2011 and 2023) with a
#                       platform key generated for this build, Secure Boot on
# Use one with:  innkeep boot ... --efi-vars my-vm.fd --efi-vars-template VARS-secureboot.fd
#
#   tools/firmware/make-vars.sh [output-dir]
#
# Needs python3, and virt-firmware for the Secure Boot template
# (pip install virt-firmware).
set -euo pipefail
OUT="$(realpath "${1:-.}")"
mkdir -p "$OUT"

# The empty, formatted store (same bytes as innkeep's own new stores).
python3 - "$OUT/VARS-blank.fd" <<'PY'
import sys
d = bytearray(b"\xff" * 0x84000)
d[:0x64] = bytes(
    [0] * 16
    + [0x8D, 0x2B, 0xF1, 0xFF, 0x96, 0x76, 0x8B, 0x4C, 0xA9, 0x85, 0x27, 0x47, 0x07, 0x5B, 0x4F, 0x50]
    + [0x00, 0x40, 0x08, 0, 0, 0, 0, 0, 0x5F, 0x46, 0x56, 0x48, 0xFF, 0xFE, 0x04, 0x00]
    + [0x48, 0, 0xAF, 0xB8, 0, 0, 0, 2, 0x84, 0, 0, 0, 0, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
    + [0x78, 0x2C, 0xF3, 0xAA, 0x7B, 0x94, 0x9A, 0x43, 0xA1, 0x80, 0x2E, 0x14, 0x4E, 0xC3, 0x77, 0x92]
    + [0xB8, 0xFF, 0x03, 0, 0x5A, 0xFE, 0, 0, 0, 0, 0, 0]
)
d[0x41000:0x41020] = bytes(
    [0x2B, 0x29, 0x58, 0x9E, 0x68, 0x7C, 0x7D, 0x49, 0xA0, 0xCE, 0x65, 0, 0xFD, 0x9F, 0x1B, 0x95]
    + [0x2C, 0xAF, 0x2C, 0x64, 0xFE, 0xFF, 0xFF, 0xFF, 0xE0, 0x0F, 0, 0, 0, 0, 0, 0]
)
open(sys.argv[1], "wb").write(d)
PY
echo "vars: $OUT/VARS-blank.fd"

if command -v virt-fw-vars >/dev/null; then
    virt-fw-vars -i "$OUT/VARS-blank.fd" -o "$OUT/VARS-secureboot.fd" \
        --enroll-generate "Innkeep VM" --secure-boot >/dev/null
    echo "vars: $OUT/VARS-secureboot.fd"
else
    echo "skipped VARS-secureboot.fd: install virt-firmware (pip install virt-firmware)" >&2
fi
