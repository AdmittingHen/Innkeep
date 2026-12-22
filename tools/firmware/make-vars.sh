#!/usr/bin/env bash
# Writes VARS-secureboot.json: a UEFI variable store for Innkeep's variable
# service with Microsoft's Secure Boot keys (KEK and db: Windows and
# third-party UEFI CAs, 2011 and 2023) and a platform key generated for this
# build, Secure Boot on. Use it with:
#
#   innkeep boot ... --efi-vars my-vm.json --efi-vars-template VARS-secureboot.json
#
#   tools/firmware/make-vars.sh [output-dir]
#
# Needs virt-firmware (pip install virt-firmware). Without a template, a VM
# starts with Secure Boot off (no keys), as a new PC does.
set -euo pipefail
OUT="$(realpath "${1:-.}")"
mkdir -p "$OUT"
if command -v virt-fw-vars >/dev/null; then
    virt-fw-vars --enroll-generate "Innkeep VM" --secure-boot \
        --output-json "$OUT/VARS-secureboot.json" 2>/dev/null
    echo "vars: $OUT/VARS-secureboot.json"
else
    echo "skipped VARS-secureboot.json: install virt-firmware (pip install virt-firmware)" >&2
fi
