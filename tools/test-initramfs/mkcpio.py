#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-or-later
"""Builds a minimal initramfs (newc cpio) with /init and /dev/console,
without needing root to create the device node.

    mkcpio.py <init-binary> <output.cpio>
"""
import os
import sys


def entry(name, mode, data=b"", rdev=(0, 0), ino=[100]):
    ino[0] += 1
    name_b = name.encode() + b"\0"
    fields = [
        ino[0], mode, 0, 0, 1, 0, len(data),
        0, 0, rdev[0], rdev[1], len(name_b), 0,
    ]
    header = b"070701" + b"".join(b"%08X" % f for f in fields)
    out = header + name_b
    out += b"\0" * (-len(out) % 4)
    out += data
    out += b"\0" * (-len(out) % 4)
    return out


def main():
    init_path, output = sys.argv[1], sys.argv[2]
    with open(init_path, "rb") as f:
        init = f.read()
    archive = b"".join([
        entry("dev", 0o040755),
        entry("dev/console", 0o020600, rdev=(5, 1)),
        entry("init", 0o100755, init),
        entry("TRAILER!!!", 0),
    ])
    archive += b"\0" * (-len(archive) % 512)
    with open(output, "wb") as f:
        f.write(archive)
    print(f"wrote {output}: {len(archive)} bytes")


if __name__ == "__main__":
    main()
