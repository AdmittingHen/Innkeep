#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-or-later
"""Wraps a FAT image (one that UEFI firmware boots: EFI/BOOT/BOOTAA64.EFI
or BOOTX64.EFI) in a minimal ISO 9660 disc with an El Torito UEFI boot
entry, the way installer DVDs boot. For testing CD/DVD drives without
xorriso.

    make-efi-iso.py FAT.img OUT.iso
"""
import struct
import sys

SECTOR = 2048


def both16(v):
    return struct.pack("<H", v) + struct.pack(">H", v)


def both32(v):
    return struct.pack("<I", v) + struct.pack(">I", v)


def dir_record(extent, size, name, is_dir=True):
    rec = bytearray(33 + len(name))
    rec[0] = len(rec) + (len(rec) & 1)
    rec[2:10] = both32(extent)
    rec[10:18] = both32(size)
    rec[18:25] = bytes([126, 12, 24, 0, 0, 0, 0])  # 2026-12-24
    rec[25] = 2 if is_dir else 0
    rec[28:32] = both16(1)
    rec[32] = len(name)
    rec[33:] = name
    return bytes(rec) + (b"\0" if len(rec) & 1 else b"")


def main():
    fat, out = sys.argv[1], sys.argv[2]
    image = open(fat, "rb").read()
    image += b"\0" * (-len(image) % SECTOR)
    PVD, BOOT, TERM, LPATH, MPATH, ROOT, CATALOG, IMAGE = 16, 17, 18, 19, 20, 21, 22, 23
    total = IMAGE + len(image) // SECTOR

    pvd = bytearray(SECTOR)
    pvd[0] = 1
    pvd[1:6] = b"CD001"
    pvd[6] = 1
    pvd[8:40] = b"INNKEEP".ljust(32)
    pvd[40:72] = b"INNKEEP_EFI".ljust(32)
    pvd[80:88] = both32(total)
    pvd[120:124] = both16(1)
    pvd[124:128] = both16(1)
    pvd[128:132] = both16(SECTOR)
    pvd[132:140] = both32(10)
    pvd[140:144] = struct.pack("<I", LPATH)
    pvd[148:152] = struct.pack(">I", MPATH)
    pvd[156:190] = dir_record(ROOT, SECTOR, b"\0")
    for off in (813, 830, 847, 864):
        pvd[off:off + 17] = b"0" * 16 + b"\0"
    pvd[881] = 1

    boot = bytearray(SECTOR)
    boot[0] = 0
    boot[1:6] = b"CD001"
    boot[6] = 1
    boot[7:39] = b"EL TORITO SPECIFICATION".ljust(32, b"\0")
    boot[0x47:0x4B] = struct.pack("<I", CATALOG)

    term = bytearray(SECTOR)
    term[0] = 255
    term[1:6] = b"CD001"
    term[6] = 1

    lpath = bytearray(SECTOR)
    lpath[0:10] = bytes([1, 0]) + struct.pack("<I", ROOT) + struct.pack("<H", 1) + b"\0\0"
    mpath = bytearray(SECTOR)
    mpath[0:10] = bytes([1, 0]) + struct.pack(">I", ROOT) + struct.pack(">H", 1) + b"\0\0"

    root = bytearray(SECTOR)
    d = dir_record(ROOT, SECTOR, b"\0") + dir_record(ROOT, SECTOR, b"\1")
    root[: len(d)] = d

    catalog = bytearray(SECTOR)
    validation = bytearray(32)
    validation[0] = 1
    validation[1] = 0xEF  # UEFI
    validation[30] = 0x55
    validation[31] = 0xAA
    s = sum(struct.unpack("<16H", bytes(validation))) & 0xFFFF
    validation[28:30] = struct.pack("<H", (-s) & 0xFFFF)
    entry = bytearray(32)
    entry[0] = 0x88  # bootable
    entry[1] = 0  # no emulation
    entry[6:8] = struct.pack("<H", 1)  # 1: the rest of the disc
    entry[8:12] = struct.pack("<I", IMAGE)
    catalog[0:32] = validation
    catalog[32:64] = entry

    with open(out, "wb") as f:
        f.write(b"\0" * SECTOR * PVD)
        for s in (pvd, boot, term, lpath, mpath, root, catalog):
            f.write(s)
        f.write(image)


if __name__ == "__main__":
    main()
