#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-or-later
"""Compares insnfuzz output from QEMU (the reference) and Innkeep.

    insnfuzz-diff.py QEMU.txt INNKEEP.log [--max N]

Instructions only one side has (UNDEFINED on the other: an extension one
of them doesn't offer) are counted, not failed. Any other difference is a
failure, printed with the instruction word (disassemble with
`echo .inst 0xWORD | aarch64-linux-gnu-as -o x.o - && aarch64-linux-gnu-objdump -d x.o`).
Exit status 1 if there are failures."""
import re
import sys

LINE = re.compile(r"^([0-9a-f]{8}) ([0-9a-f]{16})( U)?$")


def load(path):
    out = []
    for raw in open(path, "rb").read().decode("latin-1").splitlines():
        m = LINE.match(raw.strip().replace("\r", ""))
        if m:
            out.append((m.group(1), m.group(2), bool(m.group(3))))
    return out


ref, got = load(sys.argv[1]), load(sys.argv[2])
limit = int(sys.argv[sys.argv.index("--max") + 1]) if "--max" in sys.argv else 40
if len(ref) != len(got):
    print(f"line counts differ: QEMU {len(ref)}, Innkeep {len(got)}")
fails, only_qemu, only_innkeep = [], 0, 0
for (w1, h1, u1), (w2, h2, u2) in zip(ref, got):
    if w1 != w2:
        print(f"instruction streams diverge at {w1} / {w2}")
        sys.exit(1)
    if u1 != u2:
        if u2:
            only_qemu += 1
        else:
            only_innkeep += 1
        continue
    if h1 != h2:
        fails.append(w1)
print(f"{len(ref)} instructions: {len(fails)} differ, "
      f"{only_qemu} only QEMU runs, {only_innkeep} only Innkeep runs")
for w in fails[:limit]:
    print(f"  differs: {w}")
sys.exit(1 if fails or len(ref) != len(got) else 0)
