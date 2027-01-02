#!/usr/bin/env python3
"""Find which Windows DLL (and where in it) each return address of an
Innkeep "guest fastfail" trace lies in, by matching the instruction bytes
logged before each return address against the DLLs' code.

    find-code.py win-innkeep.log DIR [DIR...]

Prints every return address with its DLL+offset and the export nearest
below it, for the first fastfail trace in the log."""
import os, re, struct, sys


def sections(d):
    pe = struct.unpack_from("<I", d, 0x3C)[0]
    ns = struct.unpack_from("<H", d, pe + 6)[0]
    osz = struct.unpack_from("<H", d, pe + 20)[0]
    out = []
    for i in range(ns):
        o = pe + 24 + osz + 40 * i
        vs, va, rs, ro = struct.unpack_from("<IIII", d, o + 8)
        out.append((va, ro, rs))
    return pe, out


def exports(d, pe, secs):
    opt = pe + 24
    magic = struct.unpack_from("<H", d, opt)[0]
    dd = opt + (112 if magic == 0x20B else 96)
    rva = struct.unpack_from("<I", d, dd)[0]
    if not rva:
        return []
    def off(r):
        for va, ro, rs in secs:
            if va <= r < va + max(rs, 1):
                return ro + r - va
        return None
    e = off(rva)
    if e is None:
        return []
    nfun, nnames, afun, anames, aords = struct.unpack_from("<IIIII", d, e + 20)
    funs = [struct.unpack_from("<I", d, off(afun) + 4 * i)[0] for i in range(nfun)]
    out = []
    for i in range(nnames):
        n = off(struct.unpack_from("<I", d, off(anames) + 4 * i)[0])
        o = struct.unpack_from("<H", d, off(aords) + 2 * i)[0]
        out.append((funs[o], d[n:d.index(b"\0", n)].decode()))
    return sorted(out)


def main():
    log = open(sys.argv[1], "rb").read().decode("latin1")
    i = log.index("guest fastfail")
    lines = log[i:].split("\n")
    trace = [lines[0]]
    for l in lines[1:]:
        if not l.startswith("  "):
            break
        trace.append(l)
    pc = int(re.search(r"pc (0x[0-9a-f]+)", trace[0]).group(1), 16)
    wanted = []
    for l in trace[1:]:
        m = re.search(r"(?:ret (0x[0-9a-f]+)\s+|at pc: )((?:[0-9a-f?]{8} ?){6})", l)
        if m and "?" not in m.group(2):
            ret = int(m.group(1), 16) if m.group(1) else pc + 4
            pat = b"".join(struct.pack("<I", int(w, 16)) for w in m.group(2).split())
            wanted.append((ret, pat))
    found = {r: [] for r, _ in wanted}
    hits = []
    for top in sys.argv[2:]:
        for root, _, files in os.walk(top):
            for f in files:
                if not f.lower().endswith((".dll", ".exe", ".sys")):
                    continue
                p = os.path.join(root, f)
                try:
                    d = open(p, "rb").read()
                    pe, secs = sections(d)
                except Exception:
                    continue
                for ret, pat in wanted:
                    for m in re.finditer(re.escape(pat), d):
                        fo = m.start() + 20
                        for va, ro, rs in secs:
                            if ro <= fo < ro + rs and ((va + fo - ro) & 0xFFF) == (ret & 0xFFF):
                                rva = va + fo - ro
                                near = [x for x in exports(d, pe, secs) if x[0] <= rva]
                                sym = f" ({near[-1][1]}+{rva - near[-1][0]:#x})" if near else ""
                                found[ret].append(f"{f}+{rva:#x}{sym}")
                                hits.append((ret, p, d, pe, rva))
    print(trace[0])
    for ret, _ in wanted:
        print(f"  {ret:#x}  {', '.join(found[ret]) or '?'}")
    # With DISASM=1, the code before each return address (the call and
    # what led to it), for DLLs other than the usual runtime ones.
    if os.environ.get("DISASM"):
        import subprocess
        done = set()
        for ret, p, d, pe, rva in hits:
            if (p, rva) in done or os.path.basename(p).lower() in ("ntdll.dll", "kernelbase.dll"):
                continue
            done.add((p, rva))
            base = struct.unpack_from("<Q", d, pe + 24 + 24)[0]
            before = int(os.environ.get("DISASM_BEFORE", "0x100"), 16)
            print(f"\n==== {os.path.basename(p)}+{rva:#x} (return address {ret:#x})", flush=True)
            subprocess.run(["llvm-objdump", "-d", "--no-show-raw-insn",
                            f"--start-address={base + rva - before:#x}",
                            f"--stop-address={base + rva + 8:#x}", p])


def extras(dirs):
    """THROWINFO="dll:rva,..." prints the C++ type names a ThrowInfo
    throws; DISASM_AT="dll:rva:len,..." disassembles those ranges."""
    want = {}
    for spec in filter(None, os.environ.get("THROWINFO", "").split(",")):
        dll, rva = spec.split(":")
        want.setdefault(dll.lower(), []).append(("ti", int(rva, 16), 0))
    for spec in filter(None, os.environ.get("DISASM_AT", "").split(",")):
        dll, rva, n = spec.split(":")
        want.setdefault(dll.lower(), []).append(("da", int(rva, 16), int(n, 16)))
    if not want:
        return
    import subprocess
    for top in dirs:
        for root, _, files in os.walk(top):
            for f in files:
                if f.lower() not in want:
                    continue
                p = os.path.join(root, f)
                d = open(p, "rb").read()
                pe, secs = sections(d)
                base = struct.unpack_from("<Q", d, pe + 24 + 24)[0]
                def off(r):
                    for va, ro, rs in secs:
                        if va <= r < va + rs:
                            return ro + r - va
                    raise ValueError(hex(r))
                for kind, rva, n in want.pop(f.lower()):
                    if kind == "ti":
                        words = struct.unpack_from("<8I", d, off(rva))
                        print(f"{f} throwinfo {rva:#x} raw: " + " ".join(f"{w:08x}" for w in words))
                        cta = next((w for w in words[1:4] if w and w < len(d) * 4), 0)
                        try:
                            off(cta)
                        except ValueError:
                            continue
                        count = struct.unpack_from("<i", d, off(cta))[0]
                        for k in range(count):
                            ct = struct.unpack_from("<I", d, off(cta) + 4 + 4 * k)[0]
                            td = struct.unpack_from("<I", d, off(ct) + 4)[0]
                            o = off(td) + 16
                            print(f"{f} throwinfo {rva:#x}: {d[o:d.index(b'\0', o)].decode()}")
                    else:
                        print(f"\n==== {f}+{rva:#x}", flush=True)
                        subprocess.run(["llvm-objdump", "-d", "--no-show-raw-insn",
                                        f"--start-address={base + rva:#x}",
                                        f"--stop-address={base + rva + n:#x}", p])
                        sys.stdout.flush()


main()
extras(sys.argv[2:])
