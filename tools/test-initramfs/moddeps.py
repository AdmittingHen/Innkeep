#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-or-later
"""Prints the module files (relative to MODDIR) needed to load MODULES,
dependencies first, from MODDIR/modules.dep.

    moddeps.py <lib/modules/VERSION> <module>...
"""
import os
import sys


def norm(name):
    base = os.path.basename(name)
    for ext in (".zst", ".xz", ".gz"):
        if base.endswith(ext):
            base = base[: -len(ext)]
    return base[:-3].replace("-", "_") if base.endswith(".ko") else base.replace("-", "_")


def main():
    moddir, wanted = sys.argv[1], sys.argv[2:]
    deps, path = {}, {}
    with open(os.path.join(moddir, "modules.dep")) as f:
        for line in f:
            target, _, rest = line.partition(":")
            n = norm(target)
            path[n] = target
            deps[n] = [norm(d) for d in rest.split()]
    order, seen = [], set()

    def visit(n):
        if n in seen:
            return
        seen.add(n)
        for d in deps.get(n, []):
            visit(d)
        if n in path:
            order.append(path[n])

    for w in wanted:
        n = norm(w)
        if n not in path:
            print(f"moddeps: {w} not found (built in?)", file=sys.stderr)
            continue
        visit(n)
    print("\n".join(order))


main()
